//! The offline-code reserve for closing the shift covers EVERY document that takes an offline
//! code inside an open shift — not only a sale and a return.
//!
//! `inline::enforce_offline_close_reserve` keeps, while the register works offline in an open
//! shift with an OPEN offline session, the codes the shift needs to be CLOSED offline: the
//! session BEGIN (if it is not issued yet), the Z, and the BEGIN of a next session (the link may
//! return and drop again before the Z — PRRO_GATE-03el). Until this change only a SELL / RETURN was
//! held to it; a service cash in / out and the cash advance to a card (EPZ) — accepted offline in
//! the same shift and given an offline code at signing like a receipt
//! (`stage_sign::resolve_offline_dps_code` draws one for every offline-origin document, whatever
//! its type) — could spend the Z's code, and the shift could then not be closed until the link
//! returned. Now every document that takes a code is held to the reserve except those that end
//! the shift or carry the session (Z, shift close, BEGIN, END).
//!
//! The refusal is the existing one: `OFFLINE_CODE_RESERVE_HELD`, row-less (503), before anything
//! is minted — not the document, not its lazy BEGIN; the pool stays as it was.
//!
//! An offline SHIFT_OPEN (operator's decision 2, 2026-12-20; PRRO_GATE-eww) is held to the same
//! reserve: it must leave the codes of the shift's close after its own (and its BEGIN's). Its refusal
//! has its own code, `OFFLINE_CODES_TOO_FEW_FOR_SHIFT` (503, retryable the same way), naming the
//! codes held and needed.
//!
//! The documents that end the shift are not held to the reserve. They are counted where they would
//! open the offline session (`inline::ensure_offline_session_begin`): the BEGIN's code and their
//! own, or neither is minted — `OFFLINE_CODES_TOO_FEW_TO_CLOSE` (the last tests below).
//!
//! Harness: `t2_offline_close_reserve.rs` (frozen) — boot a real `App`, the live
//! `production_write_path` binding over a stub DPS, open the shift ONLINE, GO_OFFLINE through the
//! live door, seed an exact pool, then drive offline documents through `wp.fiscalize`.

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
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000031";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const SERVICE_IN_PAYLOAD: &str =
    r#"{"schema_version":"1.0","amount_kop":15000,"name":"SERVICE_IN"}"#;
const SERVICE_OUT_PAYLOAD: &str =
    r#"{"schema_version":"1.0","amount_kop":15000,"name":"SERVICE_OUT"}"#;
const EPZ_PAYLOAD: &str = r#"{"schema_version":"1.0","sum_kop":15000,"code":"0","name":"EPZ","paymentid":2,"pay_name":"Card","pa":"M","pb":"T","pc":"P","pd":"****","pe":"A","psnm":"Visa","rrn":"R"}"#;
const TOTAL_KOP: i64 = 15000;
const RESERVE_HELD: &str = "OFFLINE_CODE_RESERVE_HELD";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ─── boot + registry harness (as in t2_offline_close_reserve.rs) ─────────────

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
    let db_path = dir.path().join("reserve_every_doc.db");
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
        // Refill watermarks 0: they can never stand in for the legal close reserve.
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
        business_ts: Some("2026-07-07T12:00:00Z".into()),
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

fn write_path(app: &App, registry: BindingsRegistry) -> Arc<dyn WritePathEntry> {
    production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(prro::services::time_budget::FixedClock::from_rfc3339(
            "2026-07-07T12:30:00Z",
        )),
    )
}

// ─── probes ──────────────────────────────────────────────────────────────────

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

/// Every document of the register as `TYPE:STATE`, in lnd order.
async fn docs(pool: &SqlitePool) -> Vec<String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT doc_type, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter().map(|(t, s)| format!("{t}:{s}")).collect()
}

async fn shift_state(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn seed_codes(pool: &SqlitePool, n: usize) {
    let codes: Vec<String> = (0..n).map(|i| format!("RSV-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
}

fn refusal_code(res: &Result<FiscalOutcome, FiscalError>) -> Option<&'static str> {
    match res {
        Err(FiscalError::OfflineRefused { code, .. }) => Some(*code),
        _ => None,
    }
}

/// Boot → online SHIFT_OPEN (Opened) → GO_OFFLINE (mode OFFLINE + an OPEN offline session).
/// The pool is left EMPTY; each test seeds its own exact count.
async fn boot_offline_opened_shift() -> (App, Arc<dyn WritePathEntry>) {
    let app = boot_app().await;
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))])
            .with_last_chk_queue(vec![Ok(kvt1("DPS-SFN-OPEN"))]),
    );
    let registry = build_registry(&app, dps).await;
    seed_boot_baseline(app.db()).await;
    let wp = write_path(&app, registry);
    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rsv-OPEN", None),
    )
    .await
    .expect("online SHIFT_OPEN must ACK");
    assert_eq!(open.document_state, DocState::Ack);
    prro::admin::go_offline(app.db(), FN, "operator net drop")
        .await
        .expect("live door: GO_OFFLINE opens the offline session");
    (app, wp)
}

/// Boot → GO_OFFLINE with NO shift (mode OFFLINE + an OPEN offline session, shift CLOSED).
async fn boot_offline_closed_shift() -> (App, Arc<dyn WritePathEntry>) {
    let app = boot_app().await;
    let registry = build_registry(&app, Arc::new(StubDpsChannel::with_queue(vec![]))).await;
    seed_boot_baseline(app.db()).await;
    let wp = write_path(&app, registry);
    prro::admin::go_offline(app.db(), FN, "operator net drop")
        .await
        .expect("live door: GO_OFFLINE opens the offline session");
    (app, wp)
}

/// Pool = just what the close takes (no BEGIN yet: BEGIN + Z = 2), then `op` offline: refused
/// `OFFLINE_CODE_RESERVE_HELD`, nothing minted, the pool intact — and the Z then closes the
/// shift offline on the two codes kept for it.
async fn pool_of_the_reserve_holds_against(op: &str, payload: &str) {
    let (app, wp) = boot_offline_opened_shift().await;
    seed_codes(app.db(), 2).await;

    let res = drive(&*wp, app.db(), entry(op, payload, "idem-rsv-op", None)).await;
    let after_op = docs(app.db()).await;
    let codes_after_op = free_codes(app.db()).await;
    let z = drive(&*wp, app.db(), entry("Z_REPORT", "{}", "idem-rsv-Z", None)).await;
    let story = format!(
        "{op} → {res:?}; documents after it {after_op:?}, free codes {codes_after_op}; \
         then Z → {z:?}; documents {:?}, free codes {}, shift {}",
        docs(app.db()).await,
        free_codes(app.db()).await,
        shift_state(app.db()).await,
    );

    assert_eq!(
        refusal_code(&res),
        Some(RESERVE_HELD),
        "an offline {op} must not take the codes kept for the close: {story}"
    );
    assert_eq!(
        codes_after_op, 2,
        "nothing drawn by the refused {op}: {story}"
    );
    assert!(
        after_op.len() == 1 && after_op[0] == "SHIFT_OPEN:ACK",
        "no row minted by the refused {op} — not it, not a lazy BEGIN: {story}"
    );
    assert_eq!(
        z.as_ref().map(|o| o.document_state).ok(),
        Some(DocState::OfflineLocalAck),
        "the Z closes the shift offline on the kept codes: {story}"
    );
    assert_eq!(free_codes(app.db()).await, 0, "{story}");
    assert_eq!(
        doc_count_by_type(app.db(), "OFFLINE_SESSION_BEGIN").await,
        1,
        "{story}"
    );
    assert_ne!(shift_state(app.db()).await, "OPENED", "{story}");
}

#[tokio::test]
async fn a_service_cash_out_offline_cannot_spend_the_codes_kept_for_the_close() {
    pool_of_the_reserve_holds_against("SERVICE_OUT", SERVICE_OUT_PAYLOAD).await;
}

#[tokio::test]
async fn a_service_cash_in_offline_cannot_spend_the_codes_kept_for_the_close() {
    pool_of_the_reserve_holds_against("SERVICE_IN", SERVICE_IN_PAYLOAD).await;
}

#[tokio::test]
async fn a_cash_advance_to_a_card_offline_cannot_spend_the_codes_kept_for_the_close() {
    pool_of_the_reserve_holds_against("CASH_ADVANCE_EPZ", EPZ_PAYLOAD).await;
}

/// The boundary, the same as a sale's: pool 4 with no BEGIN admits a service cash-out
/// (BEGIN + itself, two left for the close); then, BEGIN issued and two codes left, a service
/// cash-in is refused (it would leave one: the Z's, or the next session's BEGIN's) and the Z takes
/// its code.
#[tokio::test]
async fn a_service_document_is_admitted_while_the_close_still_has_its_codes() {
    let (app, wp) = boot_offline_opened_shift().await;
    seed_codes(app.db(), 4).await;

    let out = drive(
        &*wp,
        app.db(),
        entry("SERVICE_OUT", SERVICE_OUT_PAYLOAD, "idem-rsv-b-OUT", None),
    )
    .await;
    assert_eq!(
        out.as_ref().map(|o| o.document_state).ok(),
        Some(DocState::OfflineLocalAck),
        "free 4 ≥ itself + BEGIN + Z + next BEGIN: admitted ({out:?})"
    );
    assert_eq!(
        free_codes(app.db()).await,
        2,
        "BEGIN + SERVICE_OUT drew two"
    );

    let cash_in = drive(
        &*wp,
        app.db(),
        entry("SERVICE_IN", SERVICE_IN_PAYLOAD, "idem-rsv-b-IN", None),
    )
    .await;
    assert_eq!(
        refusal_code(&cash_in),
        Some(RESERVE_HELD),
        "the last two codes are the close's: {cash_in:?}"
    );
    assert_eq!(free_codes(app.db()).await, 2);
    assert_eq!(doc_count_by_type(app.db(), "SERVICE_IN").await, 0);

    let z = drive(
        &*wp,
        app.db(),
        entry("Z_REPORT", "{}", "idem-rsv-b-Z", None),
    )
    .await
    .expect("the Z takes its code");
    assert_eq!(z.document_state, DocState::OfflineLocalAck);
    assert_eq!(free_codes(app.db()).await, 1);
}

/// A sale keeps its own refusal (unchanged): pool 2, no BEGIN → refused, nothing minted.
#[tokio::test]
async fn a_sale_is_still_held_to_the_reserve() {
    let (app, wp) = boot_offline_opened_shift().await;
    seed_codes(app.db(), 2).await;
    let res = drive(
        &*wp,
        app.db(),
        entry("SELL", SELL_PAYLOAD, "idem-rsv-s-SELL", Some(TOTAL_KOP)),
    )
    .await;
    assert_eq!(refusal_code(&res), Some(RESERVE_HELD), "{res:?}");
    assert_eq!(free_codes(app.db()).await, 2);
    assert_eq!(docs(app.db()).await, vec!["SHIFT_OPEN:ACK".to_string()]);
}

// ─── SHIFT_OPEN: held to the same reserve (operator's decision 2, 2026-12-20) ─────────────
//
// An offline SHIFT_OPEN is admitted only if, after it takes its own code (and the session BEGIN
// takes one, when the BEGIN is not issued yet), the register still holds the codes the shift's
// close needs — the same reserve, by the same function and the same notion of a usable code as a sale
// (`inline::enforce_offline_close_reserve`). Refused `OFFLINE_CODES_TOO_FEW_FOR_SHIFT`, row-less
// (503), BEFORE the lazy BEGIN is minted: no BEGIN, no code drawn, the shift stays CLOSED; the
// answer names the codes held and the codes the open needs. (PRRO_GATE-eww)

const TOO_FEW_FOR_SHIFT: &str = "OFFLINE_CODES_TOO_FEW_FOR_SHIFT";

/// `(codes held, codes needed)` of an `OFFLINE_CODES_TOO_FEW_FOR_SHIFT` refusal.
fn too_few_for_shift(res: &Result<FiscalOutcome, FiscalError>) -> Option<(i64, i64)> {
    match res {
        Err(FiscalError::OfflineCodesTooFewForShift {
            free_codes,
            codes_needed,
            ..
        }) => Some((*free_codes, *codes_needed)),
        _ => None,
    }
}

/// Pool 2, shift CLOSED, offline, no BEGIN yet: the open needs four codes (the BEGIN, itself,
/// its Z, the BEGIN of a next session) — refused, nothing minted, both codes kept; the same on
/// three. The fourth code arrives: the same request (its key freed by the refusal) opens the
/// shift, and the Z then closes it on a code kept for it.
#[tokio::test]
async fn an_offline_shift_open_on_two_codes_is_refused_and_opens_once_its_z_has_a_code() {
    let (app, wp) = boot_offline_closed_shift().await;
    seed_codes(app.db(), 2).await;

    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rsv-c2-OPEN", None),
    )
    .await;
    let story = format!(
        "SHIFT_OPEN → {open:?}; documents {:?}, free codes {}, shift {}",
        docs(app.db()).await,
        free_codes(app.db()).await,
        shift_state(app.db()).await,
    );
    assert_eq!(
        too_few_for_shift(&open),
        Some((2, 4)),
        "two codes cannot carry the BEGIN, the open and its close: {story}"
    );
    assert_eq!(code_of_refusal(&open), Some(TOO_FEW_FOR_SHIFT), "{story}");
    assert_eq!(
        docs(app.db()).await,
        Vec::<String>::new(),
        "nothing minted — not the open, not its BEGIN: {story}"
    );
    assert_eq!(free_codes(app.db()).await, 2, "no code drawn: {story}");
    assert_eq!(shift_state(app.db()).await, "CLOSED", "{story}");

    seed_codes_tagged(app.db(), "THIRD", 1).await;
    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rsv-c2-OPEN", None),
    )
    .await;
    assert_eq!(too_few_for_shift(&open), Some((3, 4)), "{open:?}");
    assert_eq!(docs(app.db()).await, Vec::<String>::new());
    assert_eq!(free_codes(app.db()).await, 3);

    seed_codes_tagged(app.db(), "FOURTH", 1).await;
    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rsv-c2-OPEN", None),
    )
    .await;
    assert_eq!(
        open.as_ref().map(|o| o.document_state).ok(),
        Some(DocState::OfflineLocalAck),
        "four codes: the same request opens the shift ({open:?})"
    );
    assert_eq!(
        docs(app.db()).await,
        vec![
            "OFFLINE_SESSION_BEGIN:OFFLINE_LOCAL_ACK".to_string(),
            "SHIFT_OPEN:OFFLINE_LOCAL_ACK".to_string()
        ]
    );
    assert_eq!(free_codes(app.db()).await, 2, "the close's codes are kept");
    let z = drive(
        &*wp,
        app.db(),
        entry("Z_REPORT", "{}", "idem-rsv-c2-Z", None),
    )
    .await
    .expect("the Z takes a code kept for it");
    assert_eq!(z.document_state, DocState::OfflineLocalAck);
    assert_eq!(free_codes(app.db()).await, 1);
    assert_eq!(shift_state(app.db()).await, "CLOSING_LOCAL_PENDING_DRAIN");
}

/// Pool 1, shift CLOSED, offline: refused before the lazy BEGIN is minted — the BEGIN does not
/// spend the only code, nothing is minted, the shift stays CLOSED.
#[tokio::test]
async fn today_an_offline_shift_open_on_one_code_is_not_issued() {
    let (app, wp) = boot_offline_closed_shift().await;
    seed_codes(app.db(), 1).await;

    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rsv-c1-OPEN", None),
    )
    .await;
    let story = format!(
        "SHIFT_OPEN → {open:?}; documents {:?}, free codes {}, shift {}",
        docs(app.db()).await,
        free_codes(app.db()).await,
        shift_state(app.db()).await,
    );
    assert_eq!(
        too_few_for_shift(&open),
        Some((1, 4)),
        "one code cannot carry the BEGIN, the open and its close: {story}"
    );
    assert_eq!(
        free_codes(app.db()).await,
        1,
        "the code is not spent: {story}"
    );
    assert_eq!(
        docs(app.db()).await,
        Vec::<String>::new(),
        "no BEGIN left behind: {story}"
    );
    assert_eq!(shift_state(app.db()).await, "CLOSED", "{story}");
}

/// The usable code is the reserve's: a code row the tax service has not filled (`dps_code`
/// NULL) is not counted. Pool 4 of which one is unfilled → refused `(3, 4)`.
#[tokio::test]
async fn an_offline_shift_open_counts_only_the_codes_the_tax_service_issued() {
    let (app, wp) = boot_offline_closed_shift().await;
    seed_codes(app.db(), 3).await;
    sqlx::query(
        "INSERT INTO offline_codes (fiscal_number, code_lnd, dps_code) VALUES (?, 9999, NULL)",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .expect("an unfilled code row");

    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rsv-u-OPEN", None),
    )
    .await;
    assert_eq!(too_few_for_shift(&open), Some((3, 4)), "{open:?}");
    assert_eq!(docs(app.db()).await, Vec::<String>::new());
}

// ─── the boundaries of a sale, and the count before the session's BEGIN (PRRO_GATE-03el) ──────

/// Admit ⟺ free ≥ the sale's own + this session's BEGIN if missing + the Z + the BEGIN of a next
/// session. BEGIN missing: 3 refused, 4 admitted; BEGIN issued: 2 refused, 3 admitted. A refusal
/// mints nothing and takes no code.
#[tokio::test]
async fn a_sale_leaves_the_close_and_a_next_sessions_begin_their_codes() {
    for (begin_issued, free, admitted) in [
        (false, 3, false),
        (false, 4, true),
        (true, 2, false),
        (true, 3, true),
    ] {
        let at = format!("BEGIN issued: {begin_issued}, free: {free}");
        let (app, wp) = boot_offline_opened_shift().await;
        if begin_issued {
            seed_codes(app.db(), free + 2).await;
            let first = entry("SELL", SELL_PAYLOAD, "idem-rsv-e-1", Some(TOTAL_KOP));
            drive(&*wp, app.db(), first).await.expect("the first sale");
        } else {
            seed_codes(app.db(), free).await;
        }
        let before = docs(app.db()).await;
        assert_eq!(free_codes(app.db()).await, free as i64, "fixture: {at}");

        let sale = entry("SELL", SELL_PAYLOAD, "idem-rsv-e-2", Some(TOTAL_KOP));
        let res = drive(&*wp, app.db(), sale).await;
        if admitted {
            assert_eq!(
                res.as_ref().map(|o| o.document_state).ok(),
                Some(DocState::OfflineLocalAck),
                "{at}: {res:?}"
            );
            assert_eq!(free_codes(app.db()).await, 2, "{at}: the close's two");
        } else {
            assert_eq!(refusal_code(&res), Some(RESERVE_HELD), "{at}: {res:?}");
            assert_eq!(docs(app.db()).await, before, "{at}: nothing minted");
            assert_eq!(free_codes(app.db()).await, free as i64, "{at}: no code");
        }
    }
}

/// `(codes held, codes needed)` of an `OFFLINE_CODES_TOO_FEW_TO_CLOSE` refusal.
fn too_few_to_close(res: &Result<FiscalOutcome, FiscalError>) -> Option<(i64, i64)> {
    match res {
        Err(FiscalError::OfflineCodesTooFewToClose {
            free_codes,
            codes_needed,
            ..
        }) => Some((*free_codes, *codes_needed)),
        _ => None,
    }
}

/// `op` closes the shift, the session has no BEGIN. On no code and on one it is refused by name,
/// nothing minted, no code taken, the node as it was; the second code comes and the same request
/// (its key freed) is the BEGIN and the close.
async fn a_close_takes_the_begins_code_and_its_own_or_none(op: &str) {
    let (app, wp) = boot_offline_opened_shift().await;
    let node = "SELECT mode || ' ' || shift_state FROM node_state WHERE fiscal_number = ?";
    let node = || async {
        sqlx::query_scalar::<_, String>(node)
            .bind(FN)
            .fetch_one(app.db())
            .await
            .unwrap()
    };
    let before = node().await;
    for held in [0, 1] {
        if held == 1 {
            seed_codes(app.db(), 1).await;
        }
        let res = drive(&*wp, app.db(), entry(op, "{}", "idem-rsv-close", None)).await;
        let story = format!(
            "{op} on {held}: {res:?}; documents {:?}, free codes {}",
            docs(app.db()).await,
            free_codes(app.db()).await,
        );
        assert_eq!(too_few_to_close(&res), Some((held, 2)), "{story}");
        assert_eq!(docs(app.db()).await, ["SHIFT_OPEN:ACK"], "{story}");
        assert_eq!(free_codes(app.db()).await, held, "{story}");
        assert_eq!(node().await, before, "{story}");
    }

    seed_codes_tagged(app.db(), "SECOND", 1).await;
    let res = drive(&*wp, app.db(), entry(op, "{}", "idem-rsv-close", None)).await;
    assert_eq!(
        res.as_ref().map(|o| o.document_state).ok(),
        Some(DocState::OfflineLocalAck),
        "{op} on 2: {res:?}"
    );
    assert_eq!(
        docs(app.db()).await,
        [
            "SHIFT_OPEN:ACK".to_string(),
            "OFFLINE_SESSION_BEGIN:OFFLINE_LOCAL_ACK".to_string(),
            format!("{op}:OFFLINE_LOCAL_ACK"),
        ]
    );
    assert_eq!(free_codes(app.db()).await, 0);
    assert_eq!(shift_state(app.db()).await, "CLOSING_LOCAL_PENDING_DRAIN");
}

#[tokio::test]
async fn an_offline_z_takes_the_begins_code_and_its_own_or_none() {
    a_close_takes_the_begins_code_and_its_own_or_none("Z_REPORT").await;
}

#[tokio::test]
async fn an_offline_shift_close_takes_the_begins_code_and_its_own_or_none() {
    a_close_takes_the_begins_code_and_its_own_or_none("SHIFT_CLOSE").await;
}

/// The acquire's own refusal of an empty pool (`OFFLINE_LIFECYCLE_POOL_EMPTY`, answered 500) is a
/// backstop nothing reaches: a session's first document of any type, on any small pool, over an open
/// shift and over a closed one, is issued, or refused under another code — and a BEGIN stands alone
/// only behind a shift open refused over an open shift (PRRO_GATE-12fx).
#[tokio::test]
async fn no_first_document_of_a_session_is_refused_for_an_empty_pool_behind_its_begin() {
    for shift_open in [true, false] {
        for (op, payload, total) in [
            ("SELL", SELL_PAYLOAD, Some(TOTAL_KOP)),
            ("SERVICE_IN", SERVICE_IN_PAYLOAD, None),
            ("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, None),
            ("SHIFT_CLOSE", "{}", None),
            ("Z_REPORT", "{}", None),
        ] {
            for held in 0..=4 {
                let (app, wp) = if shift_open {
                    boot_offline_opened_shift().await
                } else {
                    boot_offline_closed_shift().await
                };
                if held > 0 {
                    seed_codes(app.db(), held).await;
                }
                let res = drive(&*wp, app.db(), entry(op, payload, "idem-rsv-any", total)).await;
                let docs = docs(app.db()).await;
                let story = format!("open: {shift_open}, {op} on {held}: {res:?}; {docs:?}");
                assert!(!story.contains("OFFLINE_LIFECYCLE_POOL_EMPTY"), "{story}");
                assert!(!story.contains("ABORTED"), "{story}");
                let begin_alone = res.is_err() && docs.iter().any(|d| d.contains("BEGIN"));
                let guard = matches!(&res, Err(FiscalError::ShiftGuardRefused { .. }))
                    || matches!(&res, Err(FiscalError::ShiftNotOpen { .. }));
                assert!(!begin_alone || guard, "{story}");
            }
        }
    }
}

/// A second shift open over an open shift, offline, the session without its BEGIN yet: refused
/// `SHIFT_ALREADY_OPEN` with nothing issued for it — no BEGIN, no code spent.
#[tokio::test]
#[ignore = "PRRO_GATE-12fx (dupmap A1): the session's BEGIN is issued and a code spent before the shift open is refused"]
async fn a_repeated_shift_open_over_an_open_shift_issues_no_begin_and_spends_no_code() {
    let (app, wp) = boot_offline_opened_shift().await;
    seed_codes(app.db(), 5).await;
    let again = entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rsv-again", None);
    let res = drive(&*wp, app.db(), again).await;
    assert!(
        matches!(
            res,
            Err(FiscalError::ShiftGuardRefused {
                code: "SHIFT_ALREADY_OPEN",
                ..
            })
        ),
        "{res:?}"
    );
    assert_eq!(shift_state(app.db()).await, "OPENED");
    assert_eq!(
        (docs(app.db()).await, free_codes(app.db()).await),
        (vec!["SHIFT_OPEN:ACK".to_string()], 5),
        "(documents, free codes) after the refusal"
    );
}

/// Code rows without a tax-service code (`prro admin seed-codes`) close no shift: the Z and the shift
/// close are refused by name before anything is minted, the shift stays open. The session has no
/// BEGIN here, and it is the BEGIN's own count that refuses (`inline::ensure_offline_session_begin`),
/// before `stage_acquire`'s gate, which counts every unused row, is asked.
#[tokio::test]
async fn codes_the_tax_service_did_not_issue_do_not_close_a_shift() {
    for op in ["Z_REPORT", "SHIFT_CLOSE"] {
        let (app, wp) = boot_offline_opened_shift().await;
        prro::admin::seed_offline_codes(app.db(), FN, 1, 5, "drill")
            .await
            .expect("seed-codes");
        let res = drive(&*wp, app.db(), entry(op, "{}", "idem-rsv-ord", None)).await;
        assert_eq!(too_few_to_close(&res), Some((0, 2)), "{op}: {res:?}");
        assert_eq!(docs(app.db()).await, ["SHIFT_OPEN:ACK"], "{op}");
        assert_eq!(shift_state(app.db()).await, "OPENED", "{op}");
    }
}

/// The same with the session's BEGIN issued, so that `stage_acquire`'s own gate is what stands
/// before the Z. CONSTRUCTED: the close reserve keeps two usable codes behind every document of an
/// open shift, so the two left are taken away by hand here; no path of the product known to do it.
#[tokio::test]
#[ignore = "dupmap B3: stage_acquire's gate counts code rows without a dps_code; the Z is minted, finds no code and is ABORTED, the register left CLOSING_LOCAL_PENDING_DRAIN"]
async fn the_gate_of_an_offline_z_counts_only_the_codes_the_tax_service_issued() {
    let (app, wp) = boot_offline_opened_shift().await;
    seed_codes(app.db(), 4).await;
    let sale = entry("SELL", SELL_PAYLOAD, "idem-rsv-g-1", Some(TOTAL_KOP));
    drive(&*wp, app.db(), sale).await.expect("BEGIN and a sale");
    sqlx::query("DELETE FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    prro::admin::seed_offline_codes(app.db(), FN, 101, 105, "drill")
        .await
        .expect("seed-codes");
    let before = docs(app.db()).await;

    let z = drive(
        &*wp,
        app.db(),
        entry("Z_REPORT", "{}", "idem-rsv-g-Z", None),
    )
    .await;

    assert!(z.is_err(), "no usable code: {z:?}");
    assert_eq!(
        (docs(app.db()).await, shift_state(app.db()).await),
        (before, "OPENED".to_string()),
        "refused before anything was minted: {z:?}"
    );
}

/// The code a refusal carries (the code-bearing variants and this one).
fn code_of_refusal(res: &Result<FiscalOutcome, FiscalError>) -> Option<&'static str> {
    match res {
        Err(FiscalError::OfflineRefused { code, .. }) => Some(*code),
        Err(FiscalError::OfflineCodesTooFewForShift { .. }) => Some(TOO_FEW_FOR_SHIFT),
        _ => None,
    }
}

async fn seed_codes_tagged(pool: &SqlitePool, tag: &str, n: usize) {
    let codes: Vec<String> = (0..n).map(|i| format!("RSV-{tag}-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
}
