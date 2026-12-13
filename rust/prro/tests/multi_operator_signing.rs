//! Pilot P1 — several operators per register, each signing with their own key.
//!
//! Operator rulings 2026-12-05 / 12-06: a register has a primary operator and additional
//! ones; every cashier has their own signing key.
//!
//! Two layers are pinned here:
//!   - the REGISTRY's selection rule (`OperatorBindings::signer_for`), case by case;
//!   - the WRITE PATH: a request naming a cashier is signed with THAT cashier's key, and a
//!     cashier the register cannot sign for is refused before anything is minted.
//!
//! How "whose key signed" is observed without inspecting signatures: the two operators'
//! certificates are given different end dates, and the shift-open key-validity guard
//! (pilot P0) refuses exactly the expiring one. Which request is refused therefore shows
//! which signing context the write path picked.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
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
use prro::runtime::bindings::{
    BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, SignerSelectError,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::handler::http_status_for_error_code;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000019";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
const NOW: &str = "2026-12-06T10:00:00Z";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&Utc)
}

/// A key that is good for a year.
fn valid() -> Key {
    Key::ValidUntil(now() + Duration::days(365))
}

/// A key that expires in an hour — the shift-open guard refuses it.
fn expiring() -> Key {
    Key::ValidUntil(now() + Duration::hours(1))
}

#[derive(Clone, Copy)]
enum Key {
    ValidUntil(DateTime<Utc>),
    /// The key file cannot be loaded at start.
    Broken,
}

/// Per-operator key behaviour, by `operator_id`.
struct Loader(HashMap<String, Key>);

#[async_trait]
impl OperatorKeyLoader for Loader {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        match self.0.get(operator_id).copied() {
            Some(Key::ValidUntil(valid_to)) => {
                let mut ctx = det_signing_ctx_for(operator_id);
                ctx.session = SigningSession::new_for_test_valid_until(
                    operator_id.to_string(),
                    [7u8; 32],
                    FIXTURE_CERT_DER.to_vec(),
                    valid_to,
                );
                Ok(ctx)
            }
            Some(Key::Broken) | None => Err(KeyLoadFailure::FileNotFound(PathBuf::from(key_path))),
        }
    }
}

async fn boot_app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("p1_multi_operator.db");
    std::mem::forget(dir);
    let db_path = db_path.display().to_string().replace('\\', "/");
    let cfg = AppConfig::from_toml(&format!(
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
    ))
    .unwrap();
    App::boot(cfg).await.unwrap()
}

fn kvt1(sfn: &str) -> CheckAck {
    CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

/// A register with the given operators (the FIRST is the primary), a closed shift, and the
/// registry + production write path over them.
async fn stand(operators: &[(&str, Key)]) -> (App, Arc<BindingsRegistry>, Arc<dyn WritePathEntry>) {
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
    for (operator_id, _) in operators {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: (*operator_id).into(),
                fiscal_number: FN.into(),
                name: "Cashier".into(),
                key_path: format!("/tmp/{operator_id}.dat"),
                key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
            },
        )
        .await
        .expect("seed operator");
    }
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))])
            .with_last_chk_queue(vec![Ok(kvt1("DPS-SFN-OPEN"))]),
    );
    let loader = Loader(
        operators
            .iter()
            .map(|(id, key)| ((*id).to_string(), *key))
            .collect(),
    );
    let registry = Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &loader)
            .await
            .expect("build_from_db"),
    );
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
        Arc::clone(&registry),
        Arc::new(FixedClock::from_rfc3339(NOW)),
    );
    (app, registry, write_path)
}

/// `SHIFT_OPEN` naming `cashier`.
async fn open_shift_as(
    wp: &dyn WritePathEntry,
    pool: &SqlitePool,
    cashier: &str,
) -> (Result<FiscalOutcome, FiscalError>, [u8; 16]) {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(SHIFT_OPEN_PAYLOAD.as_bytes()).into();
    let e = NewInboxEntry {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: "SHIFT_OPEN".into(),
        idempotency_key: format!("idem-p1-OPEN-{cashier}"),
        payload_json: SHIFT_OPEN_PAYLOAD.into(),
        payload_sha256_canonical,
        correlation_id: None,
        signed_by_cashier_id: Some(cashier.into()),
        driver_id: Some(DRIVER.into()),
        business_ts: Some(NOW.into()),
        total_sum_kop: None,
    };
    let row: InboxRow = match inbox::insert(pool, &e).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    };
    (wp.fiscalize(&row).await, request_id)
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn refusal_code(res: &Result<FiscalOutcome, FiscalError>) -> &'static str {
    match res {
        Err(FiscalError::ShiftGuardRefused { code, .. }) => code,
        other => panic!("expected a ShiftGuardRefused refusal, got {other:?}"),
    }
}

/// A pre-acquire refusal mints nothing and leaves exactly one audit row of `event_type`.
async fn assert_nothing_minted(app: &App, request_id: [u8; 16], event_type: &str, code: &str) {
    assert_eq!(
        count(app.db(), "SELECT COUNT(*) FROM fiscal_documents").await,
        0,
        "no document minted"
    );
    assert_eq!(
        count(app.db(), "SELECT COUNT(*) FROM shifts").await,
        0,
        "no shift created"
    );
    assert_eq!(
        count(app.db(), "SELECT next_lnd FROM node_state").await,
        1,
        "no local number consumed"
    );
    let payloads: Vec<String> =
        sqlx::query_scalar("SELECT event_payload_json FROM audit_log WHERE event_type = ?")
            .bind(event_type)
            .fetch_all(app.db())
            .await
            .unwrap();
    assert_eq!(payloads.len(), 1, "exactly one {event_type} audit row");
    let payload: serde_json::Value = serde_json::from_str(&payloads[0]).unwrap();
    assert_eq!(payload["code"], code);
    assert_eq!(payload["fiscal_number"], FN);
    let status: String =
        sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE request_id = ?")
            .bind(&request_id[..])
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(status, "REJECTED", "the inbox row is terminal");
}

// ── the registry's selection rule ────────────────────────────────────────────

fn signer_id(
    registry: &BindingsRegistry,
    cashier: Option<&str>,
) -> Result<String, SignerSelectError> {
    registry
        .get(FN)
        .expect("the register is bound")
        .signer_for(cashier)
        .map(|ctx| ctx.session.operator_id().to_string())
}

#[tokio::test]
async fn selection_on_a_register_with_several_operators() {
    let (_app, registry, _wp) =
        stand(&[("OP-A", valid()), ("OP-B", valid()), ("OP-C", valid())]).await;
    let binding = registry.get(FN).unwrap();
    assert_eq!(binding.primary_operator_id(), "OP-A");
    assert_eq!(binding.loaded_operator_count(), 3);
    assert_eq!(binding.sign_ctx.session.operator_id(), "OP-A");

    assert_eq!(
        signer_id(&registry, None).as_deref(),
        Ok("OP-A"),
        "nobody named: the primary"
    );
    assert_eq!(signer_id(&registry, Some("OP-A")).as_deref(), Ok("OP-A"));
    assert_eq!(signer_id(&registry, Some("OP-B")).as_deref(), Ok("OP-B"));
    assert_eq!(signer_id(&registry, Some("OP-C")).as_deref(), Ok("OP-C"));
    assert_eq!(
        signer_id(&registry, Some("OP-Z")),
        Err(SignerSelectError::CashierNotRegistered),
        "an unknown cashier never gets somebody else's key"
    );
    assert_eq!(
        signer_id(&registry, Some("")),
        Err(SignerSelectError::CashierNotRegistered)
    );
    assert_eq!(
        signer_id(&registry, Some("op-b")),
        Err(SignerSelectError::CashierNotRegistered),
        "the match is exact"
    );
}

/// One operator on the register: the rule is the same. The POS sends the cashier's INN, and
/// a name that is not this register's operator is "no such cashier" — never served with the
/// only key there is (operator ruling 2026-12-06).
#[tokio::test]
async fn selection_on_a_register_with_one_operator() {
    let (_app, registry, _wp) = stand(&[("OP-A", valid())]).await;
    assert_eq!(registry.get(FN).unwrap().loaded_operator_count(), 1);
    assert_eq!(signer_id(&registry, None).as_deref(), Ok("OP-A"));
    assert_eq!(signer_id(&registry, Some("OP-A")).as_deref(), Ok("OP-A"));
    for unknown in ["test-cashier", "anyone", "op-a", ""] {
        assert_eq!(
            signer_id(&registry, Some(unknown)),
            Err(SignerSelectError::CashierNotRegistered),
            "{unknown:?}"
        );
    }
}

/// An additional operator whose key did not load is still a REGISTERED operator: naming
/// them must not fall through to the primary's key, and the register does not turn into a
/// "one operator" register because of it.
#[tokio::test]
async fn an_operator_with_a_broken_key_stays_registered() {
    let (app, registry, _wp) = stand(&[("OP-A", valid()), ("OP-B", Key::Broken)]).await;
    assert_eq!(registry.get(FN).unwrap().loaded_operator_count(), 1);
    assert_eq!(signer_id(&registry, None).as_deref(), Ok("OP-A"));
    assert_eq!(
        signer_id(&registry, Some("OP-B")),
        Err(SignerSelectError::CashierKeyUnavailable)
    );
    assert_eq!(
        signer_id(&registry, Some("OP-Z")),
        Err(SignerSelectError::CashierNotRegistered),
        "and an unknown name is still unknown"
    );
    assert_eq!(
        count(
            app.db(),
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'OPERATOR_KEY_LOAD_FAILED'"
        )
        .await,
        1,
        "the broken key is in the audit log"
    );
}

/// The PRIMARY's key did not load: the register is not bound at all. An additional operator
/// is never promoted silently.
#[tokio::test]
async fn a_register_whose_primary_key_is_broken_is_not_bound() {
    let (app, registry, _wp) = stand(&[("OP-A", Key::Broken), ("OP-B", valid())]).await;
    assert!(
        registry.get(FN).is_none(),
        "no binding without the primary's key"
    );
    assert_eq!(registry.len(), 0);
    assert_eq!(
        count(
            app.db(),
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'OPERATOR_KEY_LOAD_FAILED'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            app.db(),
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'OPERATOR_NOT_REGISTERED'"
        )
        .await,
        1,
        "and the register is reported as having no usable operator"
    );
}

// ── the write path ───────────────────────────────────────────────────────────

/// OP-B's key is the expiring one. A shift opened AS OP-B is refused for it; a shift opened
/// as OP-A — whose key is fine — opens. So the request naming OP-B was handled with OP-B's
/// signing context, not the primary's.
#[tokio::test]
async fn a_named_additional_cashier_is_signed_with_their_own_key() {
    let (app, _registry, wp) = stand(&[("OP-A", valid()), ("OP-B", expiring())]).await;

    let (as_b, _) = open_shift_as(&*wp, app.db(), "OP-B").await;
    assert_eq!(
        refusal_code(&as_b),
        "OPERATOR_KEY_EXPIRING",
        "OP-B's own (expiring) key was the one checked"
    );

    let (as_a, _) = open_shift_as(&*wp, app.db(), "OP-A").await;
    assert_eq!(
        as_a.expect("OP-A's key is fine").document_state,
        DocState::Ack
    );
    let opener: String = sqlx::query_scalar("SELECT opened_by_cashier_id FROM shifts")
        .fetch_one(app.db())
        .await
        .unwrap();
    assert_eq!(opener, "OP-A");
}

/// The mirror image: the PRIMARY's key is the expiring one. A shift opened as OP-B opens —
/// it would be refused if the primary's context had been used.
#[tokio::test]
async fn the_primarys_key_is_not_used_for_another_cashier() {
    let (app, _registry, wp) = stand(&[("OP-A", expiring()), ("OP-B", valid())]).await;

    let (as_b, _) = open_shift_as(&*wp, app.db(), "OP-B").await;
    assert_eq!(
        as_b.expect("OP-B's key is fine").document_state,
        DocState::Ack
    );
    let opener: String = sqlx::query_scalar("SELECT opened_by_cashier_id FROM shifts")
        .fetch_one(app.db())
        .await
        .unwrap();
    assert_eq!(opener, "OP-B");
}

#[tokio::test]
async fn an_unknown_cashier_is_refused_before_anything_is_minted() {
    let (app, _registry, wp) = stand(&[("OP-A", valid()), ("OP-B", valid())]).await;
    let (res, request_id) = open_shift_as(&*wp, app.db(), "OP-Z").await;
    assert_eq!(refusal_code(&res), "CASHIER_NOT_REGISTERED");
    assert_nothing_minted(
        &app,
        request_id,
        "REQUEST_REFUSED_CASHIER_NOT_REGISTERED",
        "CASHIER_NOT_REGISTERED",
    )
    .await;
}

#[tokio::test]
async fn a_cashier_whose_key_did_not_load_is_refused_before_anything_is_minted() {
    let (app, _registry, wp) = stand(&[("OP-A", valid()), ("OP-B", Key::Broken)]).await;
    let (res, request_id) = open_shift_as(&*wp, app.db(), "OP-B").await;
    assert_eq!(refusal_code(&res), "CASHIER_KEY_UNAVAILABLE");
    assert_nothing_minted(
        &app,
        request_id,
        "REQUEST_REFUSED_CASHIER_KEY_UNAVAILABLE",
        "CASHIER_KEY_UNAVAILABLE",
    )
    .await;
}

/// One operator, end to end: their own INN opens the shift; any other name is "no such
/// cashier" and mints nothing.
#[tokio::test]
async fn a_single_operator_register_refuses_an_unknown_cashier() {
    let (app, _registry, wp) = stand(&[("OP-A", valid())]).await;

    let (unknown, request_id) = open_shift_as(&*wp, app.db(), "test-cashier").await;
    assert_eq!(refusal_code(&unknown), "CASHIER_NOT_REGISTERED");
    assert_nothing_minted(
        &app,
        request_id,
        "REQUEST_REFUSED_CASHIER_NOT_REGISTERED",
        "CASHIER_NOT_REGISTERED",
    )
    .await;

    let (own, _) = open_shift_as(&*wp, app.db(), "OP-A").await;
    assert_eq!(
        own.expect("the register's own operator").document_state,
        DocState::Ack
    );
    let opener: String = sqlx::query_scalar("SELECT opened_by_cashier_id FROM shifts")
        .fetch_one(app.db())
        .await
        .unwrap();
    assert_eq!(opener, "OP-A");
}

/// Both refusals are the operator's to fix, so they are 422 — not a 5xx a POS would retry.
#[test]
fn the_refusals_are_422() {
    assert_eq!(http_status_for_error_code("CASHIER_NOT_REGISTERED"), 422);
    assert_eq!(http_status_for_error_code("CASHIER_KEY_UNAVAILABLE"), 422);
    assert_eq!(http_status_for_error_code("CASHIER_KEY_CHANGING"), 422);
}

// ── the opener's key must be the one in force in the database (`cashier_keys`) ──────────────

/// The cashier's key was switched in the database (a renewed key) and the registry the write
/// path holds has not taken it yet: his SHIFT_OPEN is refused before anything is minted — a
/// shift opened with the old key would be continued with the new one after a restart (`-2`).
#[tokio::test]
async fn a_shift_open_with_a_key_the_database_no_longer_names_is_refused() {
    let (app, _registry, wp) = stand(&[("OP-A", valid()), ("OP-B", valid())]).await;
    let row = ops_repo::find_active_operator(app.db_secure(), FN, "OP-B")
        .await
        .unwrap()
        .unwrap();
    let pass = Coding::encode(b"renewed").unwrap();
    assert!(ops_repo::stage_next_key(
        app.db_secure(),
        row.id,
        "/tmp/OP-B-renewed.dat",
        &pass,
        NOW,
        None
    )
    .await
    .unwrap());
    let staged = ops_repo::staged_key(app.db_secure(), row.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        ops_repo::switch_to_next_key(app.db_secure(), row.id, &staged)
            .await
            .unwrap()
            .is_some()
    );

    let (res, request_id) = open_shift_as(wp.as_ref(), app.db(), "OP-B").await;
    assert_eq!(refusal_code(&res), "CASHIER_KEY_CHANGING");
    assert_nothing_minted(
        &app,
        request_id,
        "REQUEST_REFUSED_CASHIER_KEY_CHANGING",
        "CASHIER_KEY_CHANGING",
    )
    .await;
}

/// A cashier removed while the registry still holds his key cannot open a shift with it.
#[tokio::test]
async fn a_removed_cashier_cannot_open_a_shift_with_the_key_still_held() {
    let (app, registry, wp) = stand(&[("OP-A", valid()), ("OP-B", valid())]).await;
    let row = ops_repo::find_active_operator(app.db_secure(), FN, "OP-B")
        .await
        .unwrap()
        .unwrap();
    assert!(ops_repo::deactivate(app.db_secure(), row.id, None)
        .await
        .unwrap());
    assert!(registry.get(FN).unwrap().signer_for(Some("OP-B")).is_ok());

    let (res, request_id) = open_shift_as(wp.as_ref(), app.db(), "OP-B").await;
    assert_eq!(refusal_code(&res), "CASHIER_NOT_REGISTERED");
    assert_nothing_minted(
        &app,
        request_id,
        "REQUEST_REFUSED_CASHIER_NOT_REGISTERED",
        "CASHIER_NOT_REGISTERED",
    )
    .await;
}
