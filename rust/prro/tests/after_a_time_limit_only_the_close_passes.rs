//! After a time limit only the close passes (operator's decision 2026-12-20).
//!
//! Past ANY of the three time limits — the shift's 24 h, the offline session's 36 h, the month's
//! 168 h offline — the register refuses every document except what ends the shift or carries the
//! offline session (`inline::refused_past_a_time_limit`). The requirements for registers
//! (Cabinet resolution No. 199, point 7) block every mode of work once the maximum length of a
//! shift is exceeded, except those that remove the cause of the block. Until this decision only a
//! sale and a return were refused; a service cash in / out and the cash advance to a card passed.
//!
//! Pinned here, through the REAL production write path over a fixed clock:
//!   - for each limit (24 h online and offline, 36 h and 168 h offline): a service cash-in, a
//!     service cash-out, the cash advance to a card (and, as before, a sale and a return) are
//!     refused with THAT limit's code — row-less, before anything is minted: no document, no
//!     local number, no offline code, no session BEGIN, nothing sent; the refusal created
//!     nothing, so it frees the request's key (its inbox row released, PRRO_GATE-91d), and the
//!     same request sent again through the ingress is refused again with the same code, as a
//!     sale's is;
//!   - the Z is accepted past each limit — offline it is the session's first document, so its
//!     lazy BEGIN passes the same gate; a SHIFT_CLOSE is accepted past 24 h;
//!   - SHIFT_OPEN is not judged by the 24 h limit: after the Z of a shift opened 24 h ago (the
//!     clock the gate reads is still the closed shift's) the next shift opens and sells; past
//!     36 h and past 168 h it is refused as a sale is (operator's decision 2026-12-27);
//!   - the X report is served past 24 h, as before (the ingress answers it read-only);
//!   - a LIFTED offline limit (the emergency regime) refuses nothing — service cash and the cash
//!     advance to a card are issued past 36 h and past 168 h, and the crossing is recorded once;
//!     an ONLINE register is not judged by the offline limits, for service cash either.
//!
//! The CASH_WITHDRAWAL doc type never reaches the write path (the ingress refuses it as
//! unsupported, the canonical builder too), so it has no case here.
//!
//! Harness as `shift_limits_leave_the_close_open.rs` / `t3_time_budgets.rs` (frozen): a real
//! `App`, the live production binding over a stub tax service, a fixed clock; "the session is
//! 36 h old" / "the month is past 168 h" is set through the durable anchors. Made-up register
//! and names; nothing leaves the machine.

mod common;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DriverId, RequestId};
use prro::db::repositories::ingress_inbox::{
    self as inbox, InboxInsertOutcome, InboxRow, NewInboxEntry,
};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::offline_regime;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000073";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const SERVICE_IN_PAYLOAD: &str =
    r#"{"schema_version":"1.0","amount_kop":45000,"name":"SERVICE_IN"}"#;
const SERVICE_OUT_PAYLOAD: &str =
    r#"{"schema_version":"1.0","amount_kop":15000,"name":"SERVICE_OUT"}"#;
const EPZ_PAYLOAD: &str = r#"{"schema_version":"1.0","sum_kop":15000,"code":"0","name":"EPZ","paymentid":2,"pay_name":"Card","pa":"M","pb":"T","pc":"P","pd":"****","pe":"A","psnm":"Visa","rrn":"R"}"#;
const TOTAL_KOP: i64 = 15000;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

const SHIFT_24H: &str = "SHIFT_DURATION_LIMIT_EXCEEDED";
const SESSION_36H: &str = "OFFLINE_SESSION_LIMIT_EXCEEDED";
const MONTH_168H: &str = "OFFLINE_MONTH_LIMIT_EXCEEDED";

/// The SHIFT_OPEN's business time: the 24 h anchor.
const OPEN_TS: &str = "2026-07-07T12:00:00Z";
/// 30 min after `OPEN_TS`: every limit comfortably under.
const CLOCK_FRESH: &str = "2026-07-07T12:30:00Z";
/// 24 h 30 min after `OPEN_TS`.
const CLOCK_PAST_24H: &str = "2026-07-08T12:30:00Z";
/// The 168 h case: a clock late in July (the shift re-anchored fresh before it).
const CLOCK_MONTH: &str = "2026-07-20T12:30:00Z";

/// The emergency regime: both offline limits lifted.
const REGIME: &str = "[offline]\nemergency_regime = true\n";

// ─── harness ─────────────────────────────────────────────────────────────────

fn cfg_toml(db_path: &str, extra: &str) -> String {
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

{extra}
"#
    )
}

async fn boot_app(extra: &str) -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("only_the_close.db");
    std::mem::forget(dir);
    let toml_text = cfg_toml(&db_path.display().to_string().replace('\\', "/"), extra);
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

/// A stub tax service acknowledging the online documents in `sfns` order (one send + one
/// last_chk each).
fn acking(sfns: &[&str]) -> Arc<StubDpsChannel> {
    let sends = sfns.iter().map(|s| Ok(ack(s))).collect::<Vec<_>>();
    let lasts = sfns.iter().map(|s| Ok(kvt1(s))).collect::<Vec<_>>();
    Arc::new(StubDpsChannel::with_queue(sends).with_last_chk_queue(lasts))
}

fn entry_at(op: &str, payload: &str, idem: &str, total: Option<i64>, ts: &str) -> NewInboxEntry {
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
        business_ts: Some(ts.into()),
        total_sum_kop: total,
    }
}

fn entry(op: &str, payload: &str, idem: &str, total: Option<i64>) -> NewInboxEntry {
    entry_at(op, payload, idem, total, OPEN_TS)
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

async fn scalar(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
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

/// Everything a refusal before the mint must leave as it was.
#[derive(Debug, PartialEq, Eq)]
struct Ledger {
    documents: i64,
    next_lnd: i64,
    free_codes: i64,
    sessions: i64,
    sent: usize,
}

async fn ledger(pool: &SqlitePool, dps: &StubDpsChannel) -> Ledger {
    Ledger {
        documents: scalar(
            pool,
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
        )
        .await,
        next_lnd: scalar(
            pool,
            "SELECT next_lnd FROM node_state WHERE fiscal_number = ?",
        )
        .await,
        free_codes: scalar(
            pool,
            "SELECT COUNT(*) FROM offline_codes \
             WHERE fiscal_number = ? AND consumed_at IS NULL AND dps_code IS NOT NULL",
        )
        .await,
        sessions: scalar(
            pool,
            "SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ?",
        )
        .await,
        sent: dps.call_count(),
    }
}

/// How many inbox rows `request_id` has (0 once a refusal released it).
async fn inbox_rows(pool: &SqlitePool, request_id: &[u8; 16]) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox WHERE request_id = ?")
        .bind(request_id.as_slice())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The Info rows that record the release of `request_id`'s inbox row with the refusal `code`.
async fn releases_of(pool: &SqlitePool, request_id: &[u8; 16], code: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'INGRESS_NEW_ROW_RELEASED' \
         AND severity = 'INFO' AND entity_id = lower(hex(?)) \
         AND json_extract(event_payload_json, '$.code') = ?",
    )
    .bind(request_id.as_slice())
    .bind(code)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn docs_of_request(pool: &SqlitePool, request_id: &[u8; 16]) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE request_id = ?")
        .bind(request_id.as_slice())
        .fetch_one(pool)
        .await
        .unwrap()
}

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
    assert_eq!(n, 1, "one OPEN session to re-anchor");
}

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
    assert_eq!(n, 1, "one SHIFT_OPEN to re-anchor");
}

async fn seed_closed_session(pool: &SqlitePool, opened_at: &str, closed_at: &str) {
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', ?, ?)",
    )
    .bind(FN)
    .bind(opened_at)
    .bind(closed_at)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_codes(pool: &SqlitePool, n: usize) {
    let codes: Vec<String> = (0..n).map(|i| format!("ONLYZ-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
}

async fn go_offline(app: &App) {
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("GO_OFFLINE opens the offline session");
}

/// One register under test: the app, the production write path, and its stub tax service.
struct Rig {
    app: App,
    wp: Arc<dyn WritePathEntry>,
    dps: Arc<StubDpsChannel>,
}

/// Boot with `extra` config → register + cashier → the register ONLINE with its shift opened
/// online at `OPEN_TS`, through the live binding with the clock at `clock`; the stub
/// acknowledges `sfns` (the first is the SHIFT_OPEN's).
async fn opened_shift(extra: &str, clock: &str, sfns: &[&str]) -> Rig {
    let app = boot_app(extra).await;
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
    let dps = acking(sfns);
    let registry =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps.clone(), &FixtureLoader)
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
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-oz-OPEN", None),
    )
    .await;
    assert_eq!(state_of(&open), Some(DocState::Ack), "{open:?}");
    Rig { app, wp, dps }
}

/// The documents that are no close: each must be refused with `code` and leave nothing behind.
/// A sale and a return were refused before the decision too; service cash in / out and the cash
/// advance to a card are what it adds.
const NOT_THE_CLOSE: &[(&str, &str, Option<i64>)] = &[
    ("SERVICE_IN", SERVICE_IN_PAYLOAD, None),
    ("SERVICE_OUT", SERVICE_OUT_PAYLOAD, None),
    ("CASH_ADVANCE_EPZ", EPZ_PAYLOAD, None),
    ("SELL", SELL_PAYLOAD, Some(TOTAL_KOP)),
    ("RETURN", SELL_PAYLOAD, Some(TOTAL_KOP)),
];

/// Every document of [`NOT_THE_CLOSE`] is refused with `code`, row-less: no document (for it or
/// a lazy BEGIN), no local number, no offline code, no session, nothing sent; the refusal created
/// nothing, so its inbox row is released, once, with an Info row naming the code (a retryable
/// refusal, not terminalised — as a sale's; PRRO_GATE-91d).
async fn every_document_but_the_close_is_refused(rig: &Rig, code: &str, tag: &str) {
    for (op, payload, total) in NOT_THE_CLOSE {
        let before = ledger(rig.app.db(), &rig.dps).await;
        let e = entry(op, payload, &format!("idem-oz-{tag}-{op}"), *total);
        let request_id = e.request_id;
        let res = drive(&*rig.wp, rig.app.db(), e).await;
        assert_eq!(
            refusal_code(&res),
            Some(code),
            "{op} past the limit is refused with the limit's code: {res:?}"
        );
        assert_eq!(
            ledger(rig.app.db(), &rig.dps).await,
            before,
            "{op}: nothing minted, numbered, drawn, opened or sent"
        );
        assert_eq!(docs_of_request(rig.app.db(), &request_id).await, 0, "{op}");
        assert_eq!(
            (
                inbox_rows(rig.app.db(), &request_id).await,
                releases_of(rig.app.db(), &request_id, code).await
            ),
            (0, 1),
            "{op}: a retryable refusal frees its key — (the request's inbox rows, the Info rows \
             of its release)"
        );
    }
}

/// The Z closes the shift past the limit; `expected` is its state (ACK online, OFFLINE_LOCAL_ACK
/// offline).
async fn the_z_is_accepted(rig: &Rig, expected: DocState, tag: &str) {
    let z = drive(
        &*rig.wp,
        rig.app.db(),
        entry("Z_REPORT", "{}", &format!("idem-oz-{tag}-Z"), None),
    )
    .await;
    assert_eq!(state_of(&z), Some(expected), "the Z past the limit: {z:?}");
    assert_eq!(doc_count_by_type(rig.app.db(), "Z_REPORT").await, 1);
}

/// Offline, the Z is the session's first document: its lazy BEGIN passes the same gate and is
/// issued with it, from the codes the refused documents left alone.
async fn the_offline_z_is_accepted_with_its_begin(rig: &Rig, codes_before: i64, tag: &str) {
    assert_eq!(
        doc_count_by_type(rig.app.db(), "OFFLINE_SESSION_BEGIN").await,
        0,
        "premise: no BEGIN yet — the refused documents minted none"
    );
    the_z_is_accepted(rig, DocState::OfflineLocalAck, tag).await;
    assert_eq!(
        doc_count_by_type(rig.app.db(), "OFFLINE_SESSION_BEGIN").await,
        1,
        "the Z's BEGIN is issued past the limit"
    );
    assert_eq!(
        ledger(rig.app.db(), &rig.dps).await.free_codes,
        codes_before - 2,
        "BEGIN + Z drew two codes"
    );
}

// ─── 24 h ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn after_24_hours_online_every_document_but_the_close_is_refused_and_the_z_passes() {
    let rig = opened_shift("", CLOCK_PAST_24H, &["DPS-OPEN", "DPS-Z"]).await;
    seed_codes(rig.app.db(), 5).await;
    every_document_but_the_close_is_refused(&rig, SHIFT_24H, "24on").await;
    the_z_is_accepted(&rig, DocState::Ack, "24on").await;
}

#[tokio::test]
async fn after_24_hours_offline_every_document_but_the_close_is_refused_and_the_z_passes() {
    let rig = opened_shift("", CLOCK_PAST_24H, &["DPS-OPEN"]).await;
    go_offline(&rig.app).await;
    // The session and the month fresh: only the 24 h limit is passed.
    set_session_opened_at(rig.app.db(), "2026-07-08T12:00:00Z").await;
    seed_codes(rig.app.db(), 5).await;
    every_document_but_the_close_is_refused(&rig, SHIFT_24H, "24off").await;
    the_offline_z_is_accepted_with_its_begin(&rig, 5, "24off").await;
}

#[tokio::test]
async fn after_24_hours_a_shift_close_is_accepted_online() {
    let rig = opened_shift("", CLOCK_PAST_24H, &["DPS-OPEN", "DPS-CLOSE"]).await;
    let close = drive(
        &*rig.wp,
        rig.app.db(),
        entry("SHIFT_CLOSE", "{}", "idem-oz-24-CLOSE", None),
    )
    .await;
    assert_eq!(state_of(&close), Some(DocState::Ack), "{close:?}");
    assert_eq!(doc_count_by_type(rig.app.db(), "SHIFT_CLOSE").await, 1);
}

/// SHIFT_OPEN is not judged by the shift clock. After the Z that clock is still the CLOSED
/// shift's (opened 24 h 30 min ago): the next shift opens all the same, and sells.
#[tokio::test]
async fn after_the_z_of_a_shift_opened_24_hours_ago_the_next_shift_opens_and_sells() {
    let rig = opened_shift(
        "",
        CLOCK_PAST_24H,
        &["DPS-OPEN", "DPS-Z", "DPS-OPEN-2", "DPS-SELL-2"],
    )
    .await;
    the_z_is_accepted(&rig, DocState::Ack, "next").await;
    let open = drive(
        &*rig.wp,
        rig.app.db(),
        entry_at(
            "SHIFT_OPEN",
            SHIFT_OPEN_PAYLOAD,
            "idem-oz-next-OPEN",
            None,
            CLOCK_PAST_24H,
        ),
    )
    .await;
    assert_eq!(state_of(&open), Some(DocState::Ack), "{open:?}");
    let sell = drive(
        &*rig.wp,
        rig.app.db(),
        entry_at(
            "SELL",
            SELL_PAYLOAD,
            "idem-oz-next-SELL",
            Some(TOTAL_KOP),
            CLOCK_PAST_24H,
        ),
    )
    .await;
    assert_eq!(state_of(&sell), Some(DocState::Ack), "{sell:?}");
}

/// The X report as before: the ingress answers it read-only, past 24 h too.
#[tokio::test]
async fn after_24_hours_the_x_report_is_still_served() {
    let rig = opened_shift("", CLOCK_PAST_24H, &["DPS-OPEN"]).await;
    let cmd: CanonicalCommand = serde_json::from_value(serde_json::json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": "X_REPORT",
        "idempotency_key": "idem-oz-24-X",
        "cashier_id": null,
        "department": null,
        "return_check_number": null,
        "payload": {"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}},
    }))
    .expect("the X report command");
    let resp = handle_command(
        &cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        rig.app.db(),
        rig.app.db_secure(),
        rig.wp.as_ref(),
    )
    .await;
    assert_eq!(resp.http_status, 200, "{resp:?}");
    assert!(
        matches!(resp.body, IngressBody::XReport(_)),
        "the X report past 24 h: {resp:?}"
    );
}

/// A 1C command of `command_type` with `payload`, for the ingress.
fn wire_command(command_type: &str, key: &str, payload: serde_json::Value) -> CanonicalCommand {
    serde_json::from_value(serde_json::json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": key,
        "cashier_id": CASHIER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    }))
    .expect("the 1C wire command")
}

/// The ingress's answer: the HTTP status and the error code (`OK` on success).
async fn through_the_ingress(rig: &Rig, cmd: &CanonicalCommand) -> (u16, String) {
    let resp = handle_command(
        cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        rig.app.db(),
        rig.app.db_secure(),
        rig.wp.as_ref(),
    )
    .await;
    match resp.body {
        IngressBody::Error(e) => (resp.http_status, e.error_code),
        _ => (resp.http_status, "OK".into()),
    }
}

/// A service cash-in past 24 h is answered exactly as a sale is: through the ingress, 503 with
/// the limit's code; the refusal created nothing, so it freed the request's key
/// (PRRO_GATE-91d) and the SAME request (the same idempotency key) sent again is a first request
/// — refused again with the same 503 while the limit stands, never `202 IN_PROGRESS`; nothing is
/// ever minted and no inbox row is left behind.
#[tokio::test]
async fn after_24_hours_a_service_cash_in_sent_twice_is_answered_as_a_sale_is() {
    let rig = opened_shift("", CLOCK_PAST_24H, &["DPS-OPEN"]).await;
    prro::runtime::bootstrap::bootstrap_fn_defaults(rig.app.db_secure(), FN)
        .await
        .expect("default tax groups and payment forms");
    let cash_in = wire_command(
        "SERVICE_IN",
        "idem-oz-24-IN-twice",
        serde_json::json!({"direction": "SALE", "goods": [], "payments": [],
            "totals": {"sale_kopecks": 45000, "return_kopecks": 0}}),
    );
    let sale = wire_command(
        "SELL",
        "idem-oz-24-SELL-twice",
        serde_json::json!({
            "direction": "SALE",
            "goods": [{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 2550,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
            "payments": [{"type": "CASH", "amount_kopecks": 2550}],
            "totals": {"sale_kopecks": 2550, "return_kopecks": 0}
        }),
    );
    let before = ledger(rig.app.db(), &rig.dps).await;
    let mut answers = Vec::new();
    for cmd in [&cash_in, &sale] {
        let first = through_the_ingress(&rig, cmd).await;
        let again = through_the_ingress(&rig, cmd).await;
        answers.push((first, again));
    }
    let refused_twice = ((503, SHIFT_24H.to_string()), (503, SHIFT_24H.to_string()));
    assert_eq!(answers[0], refused_twice, "the service cash-in");
    assert_eq!(answers[1], refused_twice, "the sale");
    assert_eq!(
        ledger(rig.app.db(), &rig.dps).await,
        before,
        "nothing minted, numbered, drawn or sent"
    );
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ? \
         AND idempotency_key IN ('idem-oz-24-IN-twice', 'idem-oz-24-SELL-twice')",
    )
    .bind(FN)
    .fetch_one(rig.app.db())
    .await
    .unwrap();
    assert_eq!(left, 0, "no inbox row is left behind by the refusals");
}

// ─── 36 h ─────────────────────────────────────────────────────────────────────

/// The register offline in a session 36 h 01 s old; the shift 30 min old (so the 24 h limit is
/// not what is judged); six offline codes — the BEGIN's, three service documents', and the two
/// the close reserve keeps (PRRO_GATE-03el).
async fn offline_past_36_hours(extra: &str) -> Rig {
    let rig = opened_shift(extra, CLOCK_FRESH, &["DPS-OPEN"]).await;
    go_offline(&rig.app).await;
    seed_codes(rig.app.db(), 6).await;
    set_session_opened_at(rig.app.db(), "2026-07-06T00:29:59Z").await;
    rig
}

#[tokio::test]
async fn past_36_hours_offline_every_document_but_the_close_is_refused_and_the_z_passes() {
    let rig = offline_past_36_hours("").await;
    every_document_but_the_close_is_refused(&rig, SESSION_36H, "36").await;
    the_offline_z_is_accepted_with_its_begin(&rig, 6, "36").await;
}

// ─── 168 h ────────────────────────────────────────────────────────────────────

/// The register offline with the month past 168 h: a CLOSED session of exactly 168 h this month
/// ending where the live session starts (no gap), the live session and the shift fresh (so
/// neither 36 h nor 24 h is what is judged); six offline codes, as above.
async fn offline_past_168_hours(extra: &str) -> Rig {
    let rig = opened_shift(extra, CLOCK_MONTH, &["DPS-OPEN"]).await;
    go_offline(&rig.app).await;
    seed_closed_session(rig.app.db(), "2026-07-13T12:00:00Z", "2026-07-20T12:00:00Z").await;
    set_session_opened_at(rig.app.db(), "2026-07-20T12:00:00Z").await;
    set_shift_open_business_ts(rig.app.db(), "2026-07-20T12:00:00Z").await;
    seed_codes(rig.app.db(), 6).await;
    rig
}

#[tokio::test]
async fn past_168_hours_offline_every_document_but_the_close_is_refused_and_the_z_passes() {
    let rig = offline_past_168_hours("").await;
    every_document_but_the_close_is_refused(&rig, MONTH_168H, "168").await;
    the_offline_z_is_accepted_with_its_begin(&rig, 6, "168").await;
}

// ─── a shift open past the offline limits (operator's decision 2026-12-27) ───

/// The register offline with its last shift — opened at `OPEN_TS`, more than 24 h before either
/// clock used here — closed online; the live session opened at `session_opened_at`; six codes.
async fn offline_with_the_shift_closed(extra: &str, clock: &str, session_opened_at: &str) -> Rig {
    let rig = opened_shift(extra, clock, &["DPS-OPEN", "DPS-Z"]).await;
    the_z_is_accepted(&rig, DocState::Ack, "closed").await;
    go_offline(&rig.app).await;
    set_session_opened_at(rig.app.db(), session_opened_at).await;
    seed_codes(rig.app.db(), 6).await;
    rig
}

/// The session 36 h 01 s old, the month far from its limit.
async fn closed_past_36_hours(extra: &str) -> Rig {
    offline_with_the_shift_closed(extra, CLOCK_PAST_24H, "2026-07-07T00:29:59Z").await
}

/// The month past 168 h (as in [`offline_past_168_hours`]), the session 30 minutes old.
async fn closed_past_168_hours(extra: &str) -> Rig {
    let rig = offline_with_the_shift_closed(extra, CLOCK_MONTH, "2026-07-20T12:00:00Z").await;
    seed_closed_session(rig.app.db(), "2026-07-13T12:00:00Z", "2026-07-20T12:00:00Z").await;
    rig
}

async fn open_the_next_shift(rig: &Rig) -> (Result<FiscalOutcome, FiscalError>, [u8; 16]) {
    let e = entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-oz-OPEN-2", None);
    let request_id = e.request_id;
    (drive(&*rig.wp, rig.app.db(), e).await, request_id)
}

/// The next shift is refused with `code` as a sale is: nothing minted, the key free again.
async fn the_next_shift_is_refused(rig: &Rig, code: &str) {
    let before = ledger(rig.app.db(), &rig.dps).await;
    let (res, request_id) = open_the_next_shift(rig).await;
    assert_eq!(refusal_code(&res), Some(code), "{res:?}");
    assert_eq!(ledger(rig.app.db(), &rig.dps).await, before);
    assert_eq!(
        (
            inbox_rows(rig.app.db(), &request_id).await,
            releases_of(rig.app.db(), &request_id, code).await
        ),
        (0, 1)
    );
}

async fn the_next_shift_opens_offline(rig: &Rig) {
    let (open, _) = open_the_next_shift(rig).await;
    assert_eq!(state_of(&open), Some(DocState::OfflineLocalAck), "{open:?}");
}

#[tokio::test]
async fn past_36_hours_offline_the_next_shift_is_not_opened() {
    let rig = closed_past_36_hours("").await;
    the_next_shift_is_refused(&rig, SESSION_36H).await;
}

#[tokio::test]
async fn past_168_hours_offline_the_next_shift_is_not_opened() {
    let rig = closed_past_168_hours("").await;
    the_next_shift_is_refused(&rig, MONTH_168H).await;
}

/// Day 2 inside both offline limits: the last shift was opened 24 h 30 min ago, and that clock is
/// not the next shift's.
#[tokio::test]
async fn on_day_2_inside_the_offline_limits_the_next_shift_opens_offline() {
    let rig = offline_with_the_shift_closed("", CLOCK_PAST_24H, "2026-07-07T00:30:01Z").await;
    the_next_shift_opens_offline(&rig).await;
}

#[tokio::test]
async fn with_the_offline_limits_lifted_the_next_shift_opens_past_36_hours() {
    let rig = closed_past_36_hours(REGIME).await;
    the_next_shift_opens_offline(&rig).await;
    let crossed = offline_regime::EVENT_SESSION_36H_PASSED;
    assert_eq!(audit_rows(rig.app.db(), crossed).await, 1);
}

#[tokio::test]
async fn with_the_offline_limits_lifted_the_next_shift_opens_past_168_hours() {
    let rig = closed_past_168_hours(REGIME).await;
    the_next_shift_opens_offline(&rig).await;
    let crossed = offline_regime::EVENT_MONTH_168H_PASSED;
    assert_eq!(audit_rows(rig.app.db(), crossed).await, 1);
}

/// SHIFT_CLOSE closes the shift past each offline limit, as the Z does.
#[tokio::test]
async fn past_the_offline_limits_a_shift_close_is_accepted() {
    for (rig, tag) in [
        (offline_past_36_hours("").await, "36"),
        (offline_past_168_hours("").await, "168"),
    ] {
        let close = drive(
            &*rig.wp,
            rig.app.db(),
            entry("SHIFT_CLOSE", "{}", &format!("idem-oz-{tag}-CLOSE"), None),
        )
        .await;
        assert_eq!(
            state_of(&close),
            Some(DocState::OfflineLocalAck),
            "past {tag} h: {close:?}"
        );
    }
}

// ─── lifted limits / online ──────────────────────────────────────────────────

/// Service cash in, out and the cash advance to a card are issued offline (`OFFLINE_LOCAL_ACK`).
async fn service_documents_are_issued_offline(rig: &Rig, tag: &str) {
    for (op, payload) in [
        ("SERVICE_IN", SERVICE_IN_PAYLOAD),
        ("SERVICE_OUT", SERVICE_OUT_PAYLOAD),
        ("CASH_ADVANCE_EPZ", EPZ_PAYLOAD),
    ] {
        let res = drive(
            &*rig.wp,
            rig.app.db(),
            entry(op, payload, &format!("idem-oz-{tag}-{op}"), None),
        )
        .await;
        assert_eq!(
            state_of(&res),
            Some(DocState::OfflineLocalAck),
            "{op} past a lifted limit is issued: {res:?}"
        );
    }
}

async fn audit_rows(pool: &SqlitePool, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn with_the_offline_limits_lifted_service_cash_passes_past_36_hours() {
    let rig = offline_past_36_hours(REGIME).await;
    service_documents_are_issued_offline(&rig, "36lift").await;
    assert_eq!(
        audit_rows(rig.app.db(), offline_regime::EVENT_SESSION_36H_PASSED).await,
        1,
        "the crossing of the lifted limit is recorded once"
    );
}

#[tokio::test]
async fn with_the_offline_limits_lifted_service_cash_passes_past_168_hours() {
    let rig = offline_past_168_hours(REGIME).await;
    service_documents_are_issued_offline(&rig, "168lift").await;
    assert_eq!(
        audit_rows(rig.app.db(), offline_regime::EVENT_MONTH_168H_PASSED).await,
        1,
        "the crossing of the lifted limit is recorded once"
    );
}

/// The offline limits are on offline work: an ONLINE register past 168 h this month issues
/// service cash online, as it sells online.
#[tokio::test]
async fn an_online_register_past_168_hours_still_issues_service_cash_online() {
    let rig = opened_shift("", CLOCK_MONTH, &["DPS-OPEN", "DPS-IN"]).await;
    set_shift_open_business_ts(rig.app.db(), "2026-07-20T12:00:00Z").await;
    seed_closed_session(rig.app.db(), "2026-07-01T00:00:00Z", "2026-07-08T00:00:00Z").await;
    let res = drive(
        &*rig.wp,
        rig.app.db(),
        entry("SERVICE_IN", SERVICE_IN_PAYLOAD, "idem-oz-online-IN", None),
    )
    .await;
    assert_eq!(state_of(&res), Some(DocState::Ack), "{res:?}");
}
