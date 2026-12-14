//! Cashier roles (operator ruling 2026-12-06): a cashier and a senior cashier.
//!
//! | | who |
//! |---|---|
//! | sell / return in a shift | only the cashier who opened it |
//! | close the shift | the cashier who opened it, or a senior cashier |
//! | service cash in / out | only the cashier who opened it (decision 2026-12-13: E39) |
//!
//! The role is the tax service's, cached in `cashier_roles` (migration 042) from its operator
//! list (`services::cashier_roles::refresh_for_register`). A cashier with no cached role is an
//! ordinary one. These run the REAL write path over a stub tax service.

#![allow(dead_code)]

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
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000029";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// The shift-open anchor: SHIFT_OPEN carries this business_ts. All clocks below
// are placed relative to it so the 24h shift budget is deterministic.
const OPEN_TS: &str = "2026-07-07T12:00:00Z";
// A clock 30min after open — every budget is comfortably UNDER its limit.
const CLOCK_FRESH: &str = "2026-07-07T12:30:00Z";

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
    let db_path = dir.path().join("cashier_roles.db");
    std::mem::forget(dir);
    let toml_text = cfg_toml(&db_path.display().to_string().replace('\\', "/"));
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
    App::boot(cfg).await.unwrap()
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

fn fn_config() -> fn_cfg::NewFnConfig {
    fn_cfg::NewFnConfig {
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
    }
}

async fn build_registry(app: &App, dps: Arc<dyn DpsChannel>) -> BindingsRegistry {
    fn_cfg::insert(app.db(), &fn_config())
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
    BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("build_from_db")
}

async fn seed_boot_baseline(pool: &SqlitePool) {
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) \
         VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(pool)
    .await
    .unwrap();
}

fn kvt1(sfn: &str) -> CheckAck {
    CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

fn shift_open_only_dps() -> Arc<dyn DpsChannel> {
    Arc::new(
        StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))])
            .with_last_chk_queue(vec![Ok(kvt1("DPS-SFN-OPEN"))]),
    )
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

async fn free_codes(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes \
         WHERE fiscal_number = ? AND consumed_at IS NULL AND dps_code IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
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

async fn doc_count_by_request_id(pool: &SqlitePool, request_id: &[u8; 16]) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE request_id = ?")
        .bind(&request_id[..])
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Force the FN's current OPEN offline session `opened_at` to `ts` — the durable
/// anchor for the 36h session budget (go_offline stamps real Utc::now, so tests
/// override it to place the session at a controlled age vs the FixedClock).
async fn set_session_opened_at(pool: &SqlitePool, ts: &str) {
    let n = sqlx::query(
        "UPDATE offline_sessions SET opened_at = ? WHERE fiscal_number = ? AND state = 'OPEN'",
    )
    .bind(ts)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "expected exactly one OPEN session to re-anchor");
}

/// Re-anchor the FN's SHIFT_OPEN doc `business_ts` — the durable anchor for the
/// 24h shift budget. Used to keep the shift budget FRESH while isolating the
/// offline-session / month axes (the shift budget is the widest wedge and is
/// checked first, so a stale shift would mask the axis under test).
async fn set_shift_open_business_ts(pool: &SqlitePool, ts: &str) {
    let n = sqlx::query(
        "UPDATE fiscal_documents SET business_ts = ? \
         WHERE fiscal_number = ? AND doc_type = 'SHIFT_OPEN'",
    )
    .bind(ts)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "expected exactly one SHIFT_OPEN doc to re-anchor");
}

async fn seed_codes(pool: &SqlitePool, n: usize) {
    let codes: Vec<String> = (0..n).map(|i| format!("CR-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
}

/// Boot → online SHIFT_OPEN (business_ts = OPEN_TS) with the given clock → the
/// wired write path (injected clock). Leaves the node ONLINE; callers GO_OFFLINE
/// + seed as needed.
// ── the register: the cashier who opens the shift and two others ───────────
use prro::db::repositories::cashier_roles::{self as roles_repo, CashierRole};
use prro::doctor::live::local_key_ids;
use prro::services::cashier_roles::{refresh_for_register, Refreshed};
use prro::transports::dps::dto::{
    CheckEnvelope, CheckSignBlob, DpsOperator, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::raw_reply::RawSendObservation;
use std::sync::Mutex;

/// Opens the shift (the register's primary operator).
const OPENER: &str = CASHIER;
const OTHER: &str = "cashier-other";
const SENIOR: &str = "cashier-senior";

fn dps(acks: &[&str]) -> Arc<StubDpsChannel> {
    Arc::new(
        StubDpsChannel::with_queue(acks.iter().map(|sfn| Ok(ack(sfn))).collect())
            .with_last_chk_queue(acks.iter().map(|sfn| Ok(kvt1(sfn))).collect()),
    )
}

struct Rig {
    app: App,
    wp: Arc<dyn WritePathEntry>,
    dps: Arc<StubDpsChannel>,
}

/// A register with three operators, the shift opened online by [`OPENER`]; the stub tax
/// service acknowledges `acks` more documents after the opening.
async fn rig(acks: &[&str]) -> Rig {
    let app = boot_app().await;
    let mut all = vec!["DPS-SFN-OPEN"];
    all.extend_from_slice(acks);
    let dps = dps(&all);
    // `build_registry` seeds the register and its primary operator; the two others are
    // added before the keys are loaded.
    fn_cfg::insert(app.db(), &fn_config())
        .await
        .expect("register");
    for (operator_id, name) in [(OPENER, "Opener"), (OTHER, "Other"), (SENIOR, "Senior")] {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: operator_id.into(),
                fiscal_number: FN.into(),
                name: name.into(),
                key_path: format!("/tmp/{operator_id}.dat"),
                key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
            },
        )
        .await
        .expect("operator");
    }
    let registry =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps.clone(), &FixtureLoader)
            .await
            .expect("registry");
    seed_boot_baseline(app.db()).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(InlineWritePath::new_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
    ));
    let open = drive(
        &*wp,
        app.db(),
        entry_as(
            OPENER,
            "SHIFT_OPEN",
            SHIFT_OPEN_PAYLOAD,
            "idem-cr-OPEN",
            None,
        ),
    )
    .await
    .expect("the shift opens online");
    assert_eq!(open.document_state, DocState::Ack);
    Rig { app, wp, dps }
}

fn entry_as(
    cashier: &str,
    op: &str,
    payload: &str,
    idem: &str,
    total: Option<i64>,
) -> NewInboxEntry {
    let mut e = entry(op, payload, idem, total);
    e.signed_by_cashier_id = Some(cashier.into());
    e
}

fn z_as(cashier: &str, idem: &str) -> NewInboxEntry {
    entry_as(cashier, "Z_REPORT", "{}", idem, None)
}

fn service_in_as(cashier: &str, idem: &str, kop: i64) -> NewInboxEntry {
    let payload = format!(r#"{{"amount_kop":{kop},"name":"SERVICE_IN","schema_version":"1.0"}}"#);
    entry_as(cashier, "SERVICE_IN", &payload, idem, None)
}

fn service_out_as(cashier: &str, idem: &str, kop: i64) -> NewInboxEntry {
    let payload = format!(r#"{{"amount_kop":{kop},"name":"SERVICE_OUT","schema_version":"1.0"}}"#);
    entry_as(cashier, "SERVICE_OUT", &payload, idem, None)
}

/// What the tax service is cached to hold for a cashier of the register.
async fn cache_role(pool: &SqlitePool, cashier: &str, senior: bool) {
    let mut roles = roles_repo::list(pool, FN).await.unwrap();
    roles.retain(|r| r.cashier_id != cashier);
    roles.push(CashierRole {
        fiscal_number: FN.into(),
        cashier_id: cashier.into(),
        senior,
        dps_status: Some(1),
        matched_by: "SKI".into(),
        refreshed_at: "2026-07-07T12:00:00Z".into(),
    });
    roles_repo::replace_for_register(pool, FN, &roles)
        .await
        .unwrap();
}

async fn shift_state(pool: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT state FROM shifts WHERE fiscal_number = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn audit_count(pool: &SqlitePool, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn guard_code(result: Result<FiscalOutcome, FiscalError>) -> &'static str {
    match result {
        Err(FiscalError::ShiftGuardRefused { code, .. }) => code,
        other => panic!("expected a cashier refusal, got {other:?}"),
    }
}

// ── closing a shift ────────────────────────────────────────────────────────

#[tokio::test]
async fn another_ordinary_cashier_cannot_close_the_shift() {
    let rig = rig(&[]).await;
    let sent = rig.dps.call_count();
    let z = z_as(OTHER, "idem-cr-1");
    let request_id = z.request_id;

    assert_eq!(
        guard_code(drive(&*rig.wp, rig.app.db(), z).await),
        "SHIFT_CLOSE_BY_OTHER_CASHIER"
    );

    // Refused before anything is minted and before the shift leaves OPENED.
    assert_eq!(shift_state(rig.app.db()).await, "OPENED");
    assert_eq!(doc_count_by_type(rig.app.db(), "Z_REPORT").await, 0);
    assert_eq!(doc_count_by_request_id(rig.app.db(), &request_id).await, 0);
    assert_eq!(rig.dps.call_count(), sent, "nothing was sent");
    assert_eq!(
        audit_count(rig.app.db(), "SHIFT_CLOSE_BY_OTHER_CASHIER").await,
        1
    );
}

#[tokio::test]
async fn a_cashier_cached_as_not_senior_cannot_close_it_either() {
    let rig = rig(&[]).await;
    cache_role(rig.app.db(), OTHER, false).await;

    assert_eq!(
        guard_code(drive(&*rig.wp, rig.app.db(), z_as(OTHER, "idem-cr-2")).await),
        "SHIFT_CLOSE_BY_OTHER_CASHIER"
    );
    assert_eq!(shift_state(rig.app.db()).await, "OPENED");
}

#[tokio::test]
async fn a_senior_cashier_closes_another_cashiers_shift() {
    let rig = rig(&["DPS-SFN-Z"]).await;
    cache_role(rig.app.db(), SENIOR, true).await;

    let outcome = drive(&*rig.wp, rig.app.db(), z_as(SENIOR, "idem-cr-3"))
        .await
        .expect("a senior cashier closes the shift");

    assert_eq!(outcome.document_state, DocState::Ack);
    assert_eq!(shift_state(rig.app.db()).await, "CLOSED");
    assert_eq!(
        audit_count(rig.app.db(), "SHIFT_CLOSE_BY_OTHER_CASHIER").await,
        0
    );
}

#[tokio::test]
async fn the_cashier_who_opened_the_shift_closes_it_whatever_their_role() {
    let rig = rig(&["DPS-SFN-Z"]).await;
    cache_role(rig.app.db(), OPENER, false).await;

    let outcome = drive(&*rig.wp, rig.app.db(), z_as(OPENER, "idem-cr-4"))
        .await
        .expect("the opener closes their own shift");

    assert_eq!(outcome.document_state, DocState::Ack);
    assert_eq!(shift_state(rig.app.db()).await, "CLOSED");
}

#[tokio::test]
async fn being_senior_on_another_register_does_not_count() {
    let rig = rig(&[]).await;
    let mut other_register = fn_config();
    other_register.fiscal_number = "4000000030".into();
    fn_cfg::insert(rig.app.db(), &other_register).await.unwrap();
    roles_repo::replace_for_register(
        rig.app.db(),
        "4000000030",
        &[CashierRole {
            fiscal_number: "4000000030".into(),
            cashier_id: OTHER.into(),
            senior: true,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-07-07T12:00:00Z".into(),
        }],
    )
    .await
    .unwrap();

    assert_eq!(
        guard_code(drive(&*rig.wp, rig.app.db(), z_as(OTHER, "idem-cr-5")).await),
        "SHIFT_CLOSE_BY_OTHER_CASHIER"
    );
}

#[tokio::test]
async fn offline_the_cached_role_decides_just_the_same() {
    let rig = rig(&[]).await;
    cache_role(rig.app.db(), SENIOR, true).await;
    prro::admin::go_offline(rig.app.db(), FN, "net drop")
        .await
        .expect("offline");
    seed_codes(rig.app.db(), 5).await;

    assert_eq!(
        guard_code(drive(&*rig.wp, rig.app.db(), z_as(OTHER, "idem-cr-6a")).await),
        "SHIFT_CLOSE_BY_OTHER_CASHIER"
    );
    // The refused close itself is not minted. What IS issued on the way is the offline
    // session's own opening document (it precedes the first offline document whatever that
    // document is, and takes one code) — the next offline document would have issued it.
    assert_eq!(doc_count_by_type(rig.app.db(), "Z_REPORT").await, 0);
    assert_eq!(
        doc_count_by_type(rig.app.db(), "OFFLINE_SESSION_BEGIN").await,
        1
    );
    assert_eq!(free_codes(rig.app.db()).await, 4);
    assert_eq!(shift_state(rig.app.db()).await, "OPENED");

    let outcome = drive(&*rig.wp, rig.app.db(), z_as(SENIOR, "idem-cr-6b"))
        .await
        .expect("the senior cashier closes the shift offline");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
}

// ── service cash ───────────────────────────────────────────────────────────

/// The name is kept (the test inventory forbids renames); since the operator decision of
/// 2026-12-13 (E39: the tax service refused a senior cashier's service cash in another's
/// shift) service cash in another's shift is for NOBODY — an ordinary and a senior cashier
/// alike are refused before anything is minted or sent.
#[tokio::test]
async fn service_cash_in_anothers_shift_is_for_a_senior_cashier_only() {
    let rig = rig(&["DPS-SFN-IN"]).await;
    cache_role(rig.app.db(), SENIOR, true).await;
    // Cash in the drawer, put by the opener, so a withdrawal is judged on its signer.
    drive(
        &*rig.wp,
        rig.app.db(),
        service_in_as(OPENER, "idem-cr-7o", 15_000),
    )
    .await
    .expect("the opener puts cash in");
    let sent = rig.dps.call_count();

    // An ordinary cashier: refused, as before.
    assert_eq!(
        guard_code(
            drive(
                &*rig.wp,
                rig.app.db(),
                service_in_as(OTHER, "idem-cr-7a", 15_000)
            )
            .await
        ),
        "SIGNER_CASHIER_MISMATCH"
    );

    // A senior cashier: refused too, both directions.
    for e in [
        service_in_as(SENIOR, "idem-cr-7b", 15_000),
        service_out_as(SENIOR, "idem-cr-7c", 10_000),
    ] {
        let request_id = e.request_id;
        assert_eq!(
            guard_code(drive(&*rig.wp, rig.app.db(), e).await),
            "SIGNER_CASHIER_MISMATCH"
        );
        assert_eq!(doc_count_by_request_id(rig.app.db(), &request_id).await, 0);
    }
    assert_eq!(rig.dps.call_count(), sent, "nothing was sent");
}

#[tokio::test]
async fn the_opener_does_service_cash_without_any_role() {
    let rig = rig(&["DPS-SFN-IN"]).await;

    let put = drive(
        &*rig.wp,
        rig.app.db(),
        service_in_as(OPENER, "idem-cr-8", 15_000),
    )
    .await
    .expect("the opener puts cash in");

    assert_eq!(put.document_state, DocState::Ack);
}

// ── selling stays the opener's ─────────────────────────────────────────────

#[tokio::test]
async fn a_senior_cashier_still_does_not_sell_in_anothers_shift() {
    let rig = rig(&[]).await;
    cache_role(rig.app.db(), SENIOR, true).await;
    let sent = rig.dps.call_count();

    assert_eq!(
        guard_code(
            drive(
                &*rig.wp,
                rig.app.db(),
                entry_as(SENIOR, "SELL", SELL_PAYLOAD, "idem-cr-9", Some(TOTAL_KOP)),
            )
            .await
        ),
        "SIGNER_CASHIER_MISMATCH"
    );
    assert_eq!(
        rig.dps.call_count(),
        sent,
        "the sale never reached the wire"
    );
}

// ── the cache ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn replacing_a_registers_roles_drops_who_is_gone_and_leaves_other_registers() {
    let (app, pool) = {
        let app = boot_app().await;
        (app.clone(), app.db().clone())
    };
    fn_cfg::insert(&pool, &fn_config()).await.unwrap();
    let mut second = fn_config();
    second.fiscal_number = "4000000030".into();
    fn_cfg::insert(&pool, &second).await.unwrap();
    let role = |register: &str, cashier: &str, senior: bool| CashierRole {
        fiscal_number: register.into(),
        cashier_id: cashier.into(),
        senior,
        dps_status: Some(1),
        matched_by: "SKI".into(),
        refreshed_at: "t".into(),
    };
    roles_repo::replace_for_register(&pool, FN, &[role(FN, "a", true), role(FN, "b", false)])
        .await
        .unwrap();
    roles_repo::replace_for_register(&pool, "4000000030", &[role("4000000030", "a", true)])
        .await
        .unwrap();

    // "a" is no longer an operator of the first register; "c" is new.
    roles_repo::replace_for_register(&pool, FN, &[role(FN, "b", true), role(FN, "c", false)])
        .await
        .unwrap();

    let now: Vec<(String, bool)> = roles_repo::list(&pool, FN)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.cashier_id, r.senior))
        .collect();
    assert_eq!(now, vec![("b".into(), true), ("c".into(), false)]);
    assert_eq!(
        roles_repo::list(&pool, "4000000030").await.unwrap().len(),
        1
    );
    drop(app);
}

// ── learning the roles from the tax service ────────────────────────────────

/// A tax service that answers the operator list; everything else is the plain stub.
struct OperatorsDps {
    inner: StubDpsChannel,
    answer: Mutex<Option<Vec<DpsOperator>>>,
}

impl OperatorsDps {
    fn answering(operators: Option<Vec<DpsOperator>>) -> Self {
        Self {
            inner: StubDpsChannel::with_queue(vec![]),
            answer: Mutex::new(operators),
        }
    }
}

#[async_trait]
impl DpsChannel for OperatorsDps {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.inner.send_chk(e).await
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        self.inner.send_chk_observed(e).await
    }
    async fn last_chk(&self, s: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.inner.last_chk(s).await
    }
    async fn ping(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.inner.ping(e).await
    }
    async fn status_rro(&self, s: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.inner.status_rro(s).await
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        match self.answer.lock().unwrap().clone() {
            Some(operators) => Ok(RroInfo {
                status_rro: 0,
                open_shift: false,
                online: true,
                last_signer: String::new(),
                name: String::new(),
                name_to: String::new(),
                addr: String::new(),
                single_tax: false,
                offline_allowed: true,
                add_num: 0,
                pn: String::new(),
                operators,
                tins: String::new(),
                lnum: 0,
                name_pay: String::new(),
            }),
            None => Err(DpsError::Transport("no answer".into())),
        }
    }
    async fn ask_offline_codes(&self, e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        self.inner.ask_offline_codes(e).await
    }
}

/// A second certificate: the fixture with one byte of its public key changed. It is never
/// verified here — only its identifiers are read, and they differ.
fn second_cert() -> Vec<u8> {
    let key = prro_crypto::cms::envelope::extract_cert_pubkey_bytes(FIXTURE_CERT_DER).unwrap();
    let at = FIXTURE_CERT_DER
        .windows(key.len())
        .position(|window| window == key.as_slice())
        .expect("the public key is in the certificate");
    let mut cert = FIXTURE_CERT_DER.to_vec();
    cert[at + key.len() - 1] ^= 0x01;
    cert
}

fn listed(key_id: &str, senior: bool) -> DpsOperator {
    DpsOperator {
        serial: key_id.into(),
        status: 1,
        senior,
        isname: "Somebody".into(),
    }
}

async fn roles_of(pool: &SqlitePool) -> Vec<(String, bool, String)> {
    roles_repo::list(pool, FN)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.cashier_id, r.senior, r.matched_by))
        .collect()
}

async fn pool_with_register() -> (App, SqlitePool) {
    let app = boot_app().await;
    fn_cfg::insert(app.db(), &fn_config()).await.unwrap();
    let pool = app.db().clone();
    (app, pool)
}

fn blob() -> CheckSignBlob {
    CheckSignBlob(vec![1, 2, 3])
}

#[tokio::test]
async fn each_operator_gets_the_role_the_service_holds_for_their_key() {
    let (_app, pool) = pool_with_register().await;
    let first = local_key_ids(FIXTURE_CERT_DER).unwrap();
    let second = local_key_ids(&second_cert()).unwrap();
    assert_ne!(first.ski_hex, second.ski_hex);
    let dps = OperatorsDps::answering(Some(vec![
        listed(&first.ski_hex, false),
        // Written the way a person would: lower case, with separators.
        listed(&second.ski_hex.to_lowercase().replace("a", "a:"), true),
        listed("00AA11", true),
    ]));
    let operators = vec![
        ("c1".to_string(), FIXTURE_CERT_DER.to_vec()),
        ("c2".to_string(), second_cert()),
    ];

    let done = refresh_for_register(&pool, &dps, &blob(), FN, &operators, "2026-12-07T10:00:00Z")
        .await
        .expect("refresh");

    assert_eq!(
        done,
        Refreshed {
            cashiers: 2,
            seniors: 1,
            not_listed: 0
        }
    );
    assert_eq!(
        roles_of(&pool).await,
        vec![
            ("c1".into(), false, "SKI".into()),
            ("c2".into(), true, "SKI".into())
        ]
    );
}

#[tokio::test]
async fn an_operator_the_service_does_not_list_is_an_ordinary_cashier() {
    let (_app, pool) = pool_with_register().await;
    let operators = vec![("c1".to_string(), FIXTURE_CERT_DER.to_vec())];

    // Somebody else's key is listed as senior; ours is not there.
    let dps = OperatorsDps::answering(Some(vec![listed("00AA11", true)]));
    let done = refresh_for_register(&pool, &dps, &blob(), FN, &operators, "t")
        .await
        .unwrap();
    assert_eq!(
        done,
        Refreshed {
            cashiers: 1,
            seniors: 0,
            not_listed: 1
        }
    );
    assert_eq!(
        roles_of(&pool).await,
        vec![("c1".into(), false, "NOT_LISTED".into())]
    );

    // An empty list is the same.
    let dps = OperatorsDps::answering(Some(vec![]));
    refresh_for_register(&pool, &dps, &blob(), FN, &operators, "t")
        .await
        .unwrap();
    assert_eq!(
        roles_of(&pool).await,
        vec![("c1".into(), false, "NOT_LISTED".into())]
    );
}

/// The fixture with its SubjectKeyIdentifier extension set to the Kupyna-256 identifier of
/// its own key — the shape of a DSTU 7564 certificate (КНЕДП "Україна", CA 2602) — or,
/// with `false`, with that extension turned into another one (no SKI extension at all).
/// Returns the certificate and the key's GOST and Kupyna identifiers (uppercase hex).
fn cert_with_ski_extension(kupyna: bool) -> (Vec<u8>, String, String) {
    use prro_crypto::cms::envelope::{
        compute_ski, compute_ski_kupyna, extract_cert_pubkey_bytes, extract_cert_ski_extension,
    };
    let key = extract_cert_pubkey_bytes(FIXTURE_CERT_DER).unwrap();
    let (gost, kupyna_id) = (compute_ski(&key), compute_ski_kupyna(&key));
    let ext = extract_cert_ski_extension(FIXTURE_CERT_DER).expect("the fixture has an SKI");
    let mut cert = FIXTURE_CERT_DER.to_vec();
    if kupyna {
        let at = cert.windows(32).position(|w| w == ext.as_slice()).unwrap();
        cert[at..at + 32].copy_from_slice(&kupyna_id);
    } else {
        let at = cert
            .windows(5)
            .position(|w| w == [0x06, 0x03, 0x55, 0x1D, 0x0E])
            .unwrap();
        cert[at + 4] = 0x7F;
    }
    let hex = |v: &[u8; 32]| v.iter().map(|b| format!("{b:02X}")).collect::<String>();
    (cert, hex(&gost), hex(&kupyna_id))
}

/// A senior cashier whose certificate is a DSTU 7564 one: the service lists it by the
/// Kupyna identifier (the certificate's SKI extension). It is found by that identifier and
/// keeps its senior role — and still is when the certificate carries no SKI extension.
#[tokio::test]
async fn a_key_listed_by_its_kupyna_identifier_is_found_and_keeps_its_role() {
    for with_extension in [true, false] {
        let (_app, pool) = pool_with_register().await;
        let (cert, gost, kupyna) = cert_with_ski_extension(with_extension);
        let key = local_key_ids(&cert).unwrap();
        assert_eq!(&key.ski_hex, if with_extension { &kupyna } else { &gost });
        let dps = OperatorsDps::answering(Some(vec![
            listed("00AA11", false),
            // Written the way the service writes it: lower case.
            listed(&kupyna.to_lowercase(), true),
        ]));
        let operators = vec![("c1".to_string(), cert)];

        let done = refresh_for_register(&pool, &dps, &blob(), FN, &operators, "t")
            .await
            .unwrap();

        assert_eq!((done.seniors, done.not_listed), (1, 0), "{with_extension}");
        assert_eq!(
            roles_of(&pool).await,
            vec![("c1".into(), true, "SKI".into())],
            "{with_extension}"
        );
    }
}

#[tokio::test]
async fn a_key_found_by_its_certificate_serial_counts_too() {
    let (_app, pool) = pool_with_register().await;
    let key = local_key_ids(FIXTURE_CERT_DER).unwrap();
    let dps = OperatorsDps::answering(Some(vec![listed(&key.cert_serial_hex, true)]));
    let operators = vec![("c1".to_string(), FIXTURE_CERT_DER.to_vec())];

    refresh_for_register(&pool, &dps, &blob(), FN, &operators, "t")
        .await
        .unwrap();

    assert_eq!(
        roles_of(&pool).await,
        vec![("c1".into(), true, "CERT_SERIAL".into())]
    );
}

#[tokio::test]
async fn when_the_service_does_not_answer_the_cached_roles_stay() {
    let (_app, pool) = pool_with_register().await;
    let key = local_key_ids(FIXTURE_CERT_DER).unwrap();
    let operators = vec![("c1".to_string(), FIXTURE_CERT_DER.to_vec())];
    let answering = OperatorsDps::answering(Some(vec![listed(&key.ski_hex, true)]));
    refresh_for_register(&pool, &answering, &blob(), FN, &operators, "t1")
        .await
        .unwrap();

    let silent = OperatorsDps::answering(None);
    let result = refresh_for_register(&pool, &silent, &blob(), FN, &operators, "t2").await;

    assert!(result.is_err());
    let cached = roles_repo::list(&pool, FN).await.unwrap();
    assert_eq!(cached.len(), 1);
    assert!(cached[0].senior);
    assert_eq!(cached[0].refreshed_at, "t1");
}

#[tokio::test]
async fn a_role_taken_away_at_the_service_is_taken_away_here_on_the_next_refresh() {
    let (_app, pool) = pool_with_register().await;
    let key = local_key_ids(FIXTURE_CERT_DER).unwrap();
    let operators = vec![("c1".to_string(), FIXTURE_CERT_DER.to_vec())];
    let senior = OperatorsDps::answering(Some(vec![listed(&key.ski_hex, true)]));
    refresh_for_register(&pool, &senior, &blob(), FN, &operators, "t1")
        .await
        .unwrap();
    assert_eq!(
        roles_of(&pool).await,
        vec![("c1".into(), true, "SKI".into())]
    );

    let ordinary = OperatorsDps::answering(Some(vec![listed(&key.ski_hex, false)]));
    refresh_for_register(&pool, &ordinary, &blob(), FN, &operators, "t2")
        .await
        .unwrap();

    assert_eq!(
        roles_of(&pool).await,
        vec![("c1".into(), false, "SKI".into())]
    );
}

// ── the periodic pass ──────────────────────────────────────────────────────

use prro::runtime::cashier_roles_refresh::{
    refresh_all, RefreshSchedule, REFRESH_EVERY, RETRY_AFTER,
};
use std::time::{Duration, Instant};

/// A register with its three operators loaded, over the given tax service.
async fn registry_over(dps: Arc<dyn DpsChannel>) -> (App, BindingsRegistry) {
    let app = boot_app().await;
    fn_cfg::insert(app.db(), &fn_config())
        .await
        .expect("register");
    for operator_id in [OPENER, OTHER, SENIOR] {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: operator_id.into(),
                fiscal_number: FN.into(),
                name: operator_id.into(),
                key_path: format!("/tmp/{operator_id}.dat"),
                key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
            },
        )
        .await
        .expect("operator");
    }
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("registry");
    (app, registry)
}

fn not_stopped() -> tokio::sync::watch::Receiver<bool> {
    tokio::sync::watch::channel(false).1
}

#[tokio::test]
async fn a_pass_writes_the_roles_of_every_loaded_operator_of_every_register() {
    let key = local_key_ids(FIXTURE_CERT_DER).unwrap();
    let dps = Arc::new(OperatorsDps::answering(Some(vec![listed(
        &key.ski_hex,
        true,
    )])));
    let (app, registry) = registry_over(dps).await;
    // A register the gateway has no binding for is skipped, not an unanswered one.
    let registers = vec![FN.to_string(), "4999999999".to_string()];

    let all_answered = refresh_all(app.db(), &registry, &registers, &not_stopped()).await;

    assert!(all_answered);
    // The three operators share the fixture's certificate, so all three are found.
    let cached: Vec<(String, bool)> = roles_repo::list(app.db(), FN)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.cashier_id, r.senior))
        .collect();
    let mut expected = vec![
        (OPENER.to_string(), true),
        (OTHER.to_string(), true),
        (SENIOR.to_string(), true),
    ];
    expected.sort();
    assert_eq!(cached, expected);
}

#[tokio::test]
async fn a_pass_the_service_did_not_answer_says_so_and_writes_nothing() {
    let dps = Arc::new(OperatorsDps::answering(None));
    let (app, registry) = registry_over(dps).await;

    let all_answered = refresh_all(app.db(), &registry, &[FN.to_string()], &not_stopped()).await;

    assert!(!all_answered);
    assert!(roles_repo::list(app.db(), FN).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_pass_ends_at_once_when_the_gateway_is_stopping() {
    let key = local_key_ids(FIXTURE_CERT_DER).unwrap();
    let dps = Arc::new(OperatorsDps::answering(Some(vec![listed(
        &key.ski_hex,
        true,
    )])));
    let (app, registry) = registry_over(dps).await;
    let (raise, stopping) = tokio::sync::watch::channel(false);
    raise.send(true).unwrap();

    let all_answered = refresh_all(app.db(), &registry, &[FN.to_string()], &stopping).await;

    assert!(!all_answered);
    assert!(roles_repo::list(app.db(), FN).await.unwrap().is_empty());
}

#[test]
fn the_next_pass_comes_after_half_an_hour_or_after_five_minutes_when_unanswered() {
    assert_eq!(REFRESH_EVERY, Duration::from_secs(1800));
    assert_eq!(RETRY_AFTER, Duration::from_secs(300));
    let start = Instant::now();
    let mut schedule = RefreshSchedule::starting(start);
    assert!(schedule.is_due(start), "the first pass is due at once");

    schedule.passed(true, start);
    assert!(!schedule.is_due(start));
    assert!(!schedule.is_due(start + REFRESH_EVERY - Duration::from_secs(1)));
    assert!(schedule.is_due(start + REFRESH_EVERY));

    schedule.passed(false, start);
    assert!(!schedule.is_due(start + RETRY_AFTER - Duration::from_secs(1)));
    assert!(schedule.is_due(start + RETRY_AFTER));
    assert!(!RefreshSchedule::starting(start + Duration::from_secs(1)).is_due(start));
}
