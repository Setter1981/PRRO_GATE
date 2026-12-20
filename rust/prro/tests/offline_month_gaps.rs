//! The monthly offline time counts the gaps between offline sessions in which no receipt was
//! registered online — Order 317, section V, point 10 (owner's ruling 2026-12-16).
//!
//! Point 10 (quoted in `docs/LEGAL_INVARIANTS.md`, INV-10): the time a register was offline is
//! the sum of each offline period "from start to end of offline" AND of the period "from end of
//! offline to the next start of offline, if in between no settlement document was registered on
//! the fiscal server in online mode". The purpose: a register must not reset its clock by coming
//! online for a minute without a real online operation.
//!
//! Pinned here, on the ONE function every reader goes through
//! (`time_budget::compute_budgets_for_fn` → `month_seconds`):
//!   - the worked example: two 10-hour sessions 2 hours apart with no online receipt between
//!     them make 22 h (before this rule: 20 h);
//!   - one online sale in the gap stops the gap counting; the same document issued offline (an
//!     offline number or `fs_mode = OFFLINE`, i.e. delivered later) or never issued does not;
//!   - a shift open or a Z registered online in the gap does not stop it either;
//!   - an ABORTED session's end (`aborted_at`) starts the gap;
//!   - a gap across the month boundary counts only its part in the month;
//!   - a gap still open (the last session ended, no next one yet) is not counted until the next
//!     session starts;
//!   - two registers do not affect each other.
//!
//! The documents are made by the REAL write path (a stub tax service acknowledges them) and then
//! placed in time by their `business_ts`; the sessions are seeded rows.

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
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::time_budget::{self, FixedClock};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000041";
const OTHER_FN: &str = "4000000042";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

/// The documents are issued at this clock (the shift is fresh).
const CLOCK_DOCS: &str = "2026-07-07T12:30:00Z";
const OPEN_TS: &str = "2026-07-07T12:00:00Z";
/// The month is read at this clock.
const NOW: &str = "2026-07-20T12:00:00Z";
/// The worked example: two 10-hour sessions, 2 hours apart.
const S1: (&str, &str) = ("2026-07-10T00:00:00Z", "2026-07-10T10:00:00Z");
const S2: (&str, &str) = ("2026-07-10T12:00:00Z", "2026-07-10T22:00:00Z");
/// Inside the gap between them.
const IN_THE_GAP: &str = "2026-07-10T11:00:00Z";

const H: i64 = 3600;

async fn boot_app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("month_gaps.db");
    std::mem::forget(dir);
    let db = db_path.display().to_string().replace('\\', "/");
    let toml = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
         secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8445\"\n"
    );
    App::boot(AppConfig::from_toml(&toml).unwrap())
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

async fn add_register(pool: &SqlitePool, fiscal_number: &str) {
    fn_cfg::insert(
        pool,
        &fn_cfg::NewFnConfig {
            fiscal_number: fiscal_number.into(),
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
        business_ts: Some(OPEN_TS.into()),
        total_sum_kop: total,
    }
}

async fn drive_ok(wp: &dyn WritePathEntry, pool: &SqlitePool, e: NewInboxEntry) {
    let row = match inbox::insert(pool, &e).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    };
    let outcome = wp.fiscalize(&row).await.expect("accepted online");
    assert_eq!(outcome.document_state, DocState::Ack);
}

/// The register ONLINE with its shift opened online, then each of `then` ("SELL" / "Z_REPORT")
/// issued online and acknowledged by the stub tax service.
async fn register_with_online_docs(then: &[&str]) -> App {
    let app = boot_app().await;
    add_register(app.db(), FN).await;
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
    let mut sfns = vec!["DPS-SFN-OPEN".to_string()];
    sfns.extend(then.iter().map(|op| format!("DPS-SFN-{op}")));
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(sfns.iter().map(|s| Ok(ack(s))).collect())
            .with_last_chk_queue(sfns.iter().map(|s| Ok(kvt1(s))).collect()),
    );
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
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
        Arc::new(FixedClock::from_rfc3339(CLOCK_DOCS)),
    );
    drive_ok(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-gap-OPEN", None),
    )
    .await;
    for (i, op) in then.iter().enumerate() {
        let idem = format!("idem-gap-{op}-{i}");
        match *op {
            "SELL" => {
                drive_ok(
                    &*wp,
                    app.db(),
                    entry("SELL", SELL_PAYLOAD, &idem, Some(15000)),
                )
                .await
            }
            "Z_REPORT" => drive_ok(&*wp, app.db(), entry("Z_REPORT", "{}", &idem, None)).await,
            other => panic!("unknown op {other}"),
        }
    }
    app
}

async fn seed_closed(pool: &SqlitePool, fiscal_number: &str, (opened, closed): (&str, &str)) {
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', ?, ?)",
    )
    .bind(fiscal_number)
    .bind(opened)
    .bind(closed)
    .execute(pool)
    .await
    .unwrap();
}

/// Place the register's document of `doc_type` at `ts`.
async fn place(pool: &SqlitePool, doc_type: &str, ts: &str) {
    let n = sqlx::query(
        "UPDATE fiscal_documents SET business_ts = ? WHERE fiscal_number = ? AND doc_type = ?",
    )
    .bind(ts)
    .bind(FN)
    .bind(doc_type)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "one {doc_type} to place");
}

async fn month(pool: &SqlitePool, fiscal_number: &str, now: &str) -> i64 {
    time_budget::compute_budgets_for_fn(pool, &FixedClock::from_rfc3339(now), fiscal_number)
        .await
        .unwrap()
        .month_seconds
        .unwrap()
}

// ════════════════════════════════════════════════════════════════════════════
#[tokio::test]
async fn two_ten_hour_sessions_two_hours_apart_with_no_online_receipt_count_22_hours() {
    let app = register_with_online_docs(&[]).await;
    seed_closed(app.db(), FN, S1).await;
    seed_closed(app.db(), FN, S2).await;

    // Before this rule the sessions alone: 20 h. The empty gap counts: 22 h.
    assert_eq!(month(app.db(), FN, NOW).await, 22 * H);
}

#[tokio::test]
async fn one_online_sale_in_the_gap_stops_the_gap_counting_an_offline_or_unissued_one_does_not() {
    let app = register_with_online_docs(&["SELL"]).await;
    seed_closed(app.db(), FN, S1).await;
    seed_closed(app.db(), FN, S2).await;
    place(app.db(), "SELL", IN_THE_GAP).await;

    assert_eq!(
        month(app.db(), FN, NOW).await,
        20 * H,
        "a sale registered online between the sessions: the gap is not offline time"
    );

    // The same sale had it been issued offline (delivered in the gap) — each mark alone.
    let set = |sql: &'static str| sqlx::query(sql).bind(FN).execute(app.db());
    set("UPDATE fiscal_documents SET fs_mode = 'OFFLINE' WHERE fiscal_number = ? AND doc_type = 'SELL'")
        .await
        .unwrap();
    assert_eq!(month(app.db(), FN, NOW).await, 22 * H, "issued offline");
    set("UPDATE fiscal_documents SET fs_mode = 'ONLINE', offline_fiscal_no = 7 WHERE fiscal_number = ? AND doc_type = 'SELL'")
        .await
        .unwrap();
    assert_eq!(month(app.db(), FN, NOW).await, 22 * H, "an offline number");
    // Not issued: a sale whose send never left (ABORTED), or one without the tax service's number.
    set("UPDATE fiscal_documents SET offline_fiscal_no = NULL, state = 'ABORTED' WHERE fiscal_number = ? AND doc_type = 'SELL'")
        .await
        .unwrap();
    assert_eq!(month(app.db(), FN, NOW).await, 22 * H, "never issued");
    set("UPDATE fiscal_documents SET state = 'ACK', server_fiscal_no = NULL WHERE fiscal_number = ? AND doc_type = 'SELL'")
        .await
        .unwrap();
    assert_eq!(
        month(app.db(), FN, NOW).await,
        22 * H,
        "no number from the tax service"
    );
}

#[tokio::test]
async fn a_shift_open_or_a_z_registered_online_in_the_gap_does_not_stop_it() {
    let app = register_with_online_docs(&["Z_REPORT"]).await;
    seed_closed(app.db(), FN, S1).await;
    seed_closed(app.db(), FN, S2).await;

    place(app.db(), "SHIFT_OPEN", IN_THE_GAP).await;
    assert_eq!(
        month(app.db(), FN, NOW).await,
        22 * H,
        "a shift open is no receipt"
    );
    place(app.db(), "Z_REPORT", IN_THE_GAP).await;
    assert_eq!(month(app.db(), FN, NOW).await, 22 * H, "nor is a Z");
}

#[tokio::test]
async fn an_aborted_sessions_end_starts_the_gap() {
    let app = register_with_online_docs(&[]).await;
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, aborted_at) \
         VALUES (randomblob(16), ?, 'ABORTED', ?, ?)",
    )
    .bind(FN)
    .bind(S1.0)
    .bind(S1.1)
    .execute(app.db())
    .await
    .unwrap();
    seed_closed(app.db(), FN, S2).await;

    assert_eq!(month(app.db(), FN, NOW).await, 22 * H);
}

#[tokio::test]
async fn a_gap_across_the_month_boundary_counts_only_its_part_in_the_month() {
    let app = register_with_online_docs(&[]).await;
    // The last session of June ends 22:00; the first of July starts 02:00 — Kyiv time
    // (re-based 2026-12-20: the month is the Kyiv calendar month, which starts at
    // 2026-06-30T21:00Z; the times were UTC, split around 00:00Z).
    seed_closed(
        app.db(),
        FN,
        ("2026-06-30T17:00:00Z", "2026-06-30T19:00:00Z"),
    )
    .await;
    seed_closed(
        app.db(),
        FN,
        ("2026-06-30T23:00:00Z", "2026-07-01T01:00:00Z"),
    )
    .await;

    // July: its session (2 h) and the gap's July part (00:00–02:00 Kyiv, 2 h).
    assert_eq!(month(app.db(), FN, NOW).await, 4 * H);
}

#[tokio::test]
async fn a_gap_still_open_is_not_counted_until_the_next_session_starts() {
    let app = register_with_online_docs(&[]).await;
    seed_closed(app.db(), FN, S1).await;

    assert_eq!(
        month(app.db(), FN, NOW).await,
        10 * H,
        "no next session yet: only the session"
    );

    seed_closed(
        app.db(),
        FN,
        ("2026-07-15T00:00:00Z", "2026-07-15T01:00:00Z"),
    )
    .await;
    assert_eq!(
        month(app.db(), FN, NOW).await,
        (10 + 110 + 1) * H,
        "the next session started: the gap between them counts"
    );
}

#[tokio::test]
async fn two_registers_do_not_affect_each_other() {
    let app = register_with_online_docs(&["SELL"]).await;
    add_register(app.db(), OTHER_FN).await;
    for fiscal_number in [FN, OTHER_FN] {
        seed_closed(app.db(), fiscal_number, S1).await;
        seed_closed(app.db(), fiscal_number, S2).await;
    }
    place(app.db(), "SELL", IN_THE_GAP).await;

    assert_eq!(month(app.db(), FN, NOW).await, 20 * H, "its own sale");
    assert_eq!(
        month(app.db(), OTHER_FN, NOW).await,
        22 * H,
        "another register's online sale does not stop this one's gap"
    );
}
