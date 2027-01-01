//! A time limit speaks only where nothing else refuses (bd `PRRO_GATE-s3yt`), and a second close
//! of a closed shift is told that the shift is closed.
//!
//! The limits (24 h of a shift, 36 h of an offline session, 168 h of offline a month) were judged
//! before the shift's state and the register's mode were looked at. A closed shift stays
//! `node_state.current_shift_id`, its 24 h clock running, so a sale on a shift closed yesterday was
//! told `503 SHIFT_DURATION_LIMIT_EXCEEDED` — "take the Z" — where the answer is `422
//! NO_OPEN_SHIFT`; a stop, a block and a shift in manual reconciliation were hidden the same way.
//!
//! Pinned here through the production write path over a fixed clock, every limit passed:
//!   - the whole table — shift state x node mode x document — gives the code written out below,
//!     and mints nothing: where the limit is not judged, the register's own refusal stands there;
//!   - a suspicion about the registration likewise;
//!   - a second Z / SHIFT_CLOSE over a shift closed with a receipt still `SENT` (it used to run the
//!     Z gate over the closed shift: `503 Z_QUIESCENCE_PENDING`).
//!
//! Harness as `after_a_time_limit_only_the_close_passes.rs`. Made-up register and names; nothing
//! leaves the machine.

mod common;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DriverId, RequestId};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::registration_check::READ_NOT_REGISTERED_EVENT;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::dto::CheckAck;
use prro::transports::dps::error::DpsError;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000074";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

/// The shift's opening: the 24 h anchor.
const OPEN_TS: &str = "2026-07-07T12:00:00Z";
const CLOCK_FRESH: &str = "2026-07-07T12:30:00Z";
/// 24 h 30 min after `OPEN_TS`.
const CLOCK_PAST_24H: &str = "2026-07-08T12:30:00Z";

const SELL: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const SERVICE: &str = r#"{"schema_version":"1.0","amount_kop":15000,"name":"SERVICE"}"#;
const EPZ: &str = r#"{"schema_version":"1.0","sum_kop":15000,"code":"0","name":"EPZ","paymentid":2,"pay_name":"Card","pa":"M","pb":"T","pc":"P","pd":"****","pe":"A","psnm":"Visa","rrn":"R"}"#;

const SHIFT_24H: &str = "SHIFT_DURATION_LIMIT_EXCEEDED";
const SESSION_36H: &str = "OFFLINE_SESSION_LIMIT_EXCEEDED";
const MONTH_168H: &str = "OFFLINE_MONTH_LIMIT_EXCEEDED";

// ─── harness ─────────────────────────────────────────────────────────────────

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

struct Rig {
    _dir: tempfile::TempDir,
    app: App,
    dps: Arc<StubDpsChannel>,
    registry: Arc<BindingsRegistry>,
}

fn receipt(sfn: &str) -> Result<CheckAck, DpsError> {
    Ok(CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    })
}

/// A register whose shift was opened online at `OPEN_TS`; the stub takes `sfns` after it and
/// answers the questions about them with `asked`.
async fn opened_shift(sfns: &[&str], asked: Vec<Result<CheckAck, DpsError>>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("main.db").display().to_string();
    let db = db.replace('\\', "/");
    let cfg = AppConfig::from_toml(&format!(
        r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{db}_secure"

[admin_ui]
enabled = false
listen = "127.0.0.1:8445"
"#
    ))
    .unwrap();
    let app = App::boot(cfg).await.unwrap();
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
    .unwrap();
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .unwrap();
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.into(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: "/tmp/k1.dat".into(),
            key_pass_enc: Coding::encode(b"secret1").unwrap(),
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();

    let mut sends = vec![Ok(ack("SFN-OPEN"))];
    sends.extend(sfns.iter().map(|s| Ok(ack(s))));
    let mut answers = vec![receipt("SFN-OPEN")];
    answers.extend(asked);
    let dps = Arc::new(StubDpsChannel::with_queue(sends).with_last_chk_queue(answers));
    let registry =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps.clone(), &FixtureLoader)
            .await
            .unwrap();
    let rig = Rig {
        _dir: dir,
        app,
        dps,
        registry: Arc::new(registry),
    };
    let open = rig.drive(CLOCK_FRESH, "SHIFT_OPEN", "open").await;
    assert_eq!(state_of(&open), Some(DocState::Ack), "{open:?}");
    rig
}

fn state_of(res: &Result<FiscalOutcome, FiscalError>) -> Option<DocState> {
    res.as_ref().ok().map(|o| o.document_state)
}

fn code_of(res: &Result<FiscalOutcome, FiscalError>) -> String {
    match res {
        Ok(o) => format!("issued: {:?}", o.document_state),
        Err(FiscalError::ShiftNotOpen { .. }) => "NO_OPEN_SHIFT".into(),
        Err(
            FiscalError::OfflineRefused { code, .. }
            | FiscalError::ShiftGuardRefused { code, .. }
            | FiscalError::Internal { code, .. },
        ) => code.to_string(),
        Err(other) => format!("{other:?}"),
    }
}

impl Rig {
    fn write_path(&self, clock: &str) -> Arc<dyn WritePathEntry> {
        production_write_path_with_clock(
            self.app.clone(),
            self.registry.clone(),
            Arc::new(FixedClock::from_rfc3339(clock)),
        )
    }

    /// `op` under `key`, the clock at `clock`.
    async fn drive(&self, clock: &str, op: &str, key: &str) -> Result<FiscalOutcome, FiscalError> {
        let (payload, total) = match op {
            "SELL" | "RETURN" => (SELL, Some(15000)),
            "SERVICE_IN" | "SERVICE_OUT" => (SERVICE, None),
            "CASH_ADVANCE_EPZ" => (EPZ, None),
            "SHIFT_OPEN" => (r#"{"opening_sum_kop":0}"#, None),
            _ => ("{}", None),
        };
        let entry = NewInboxEntry {
            request_id: *RequestId::new().as_bytes(),
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: op.into(),
            idempotency_key: key.into(),
            payload_json: payload.into(),
            payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some(DRIVER.into()),
            business_ts: Some(OPEN_TS.into()),
            total_sum_kop: total,
        };
        let row = match inbox::insert(self.app.db(), &entry).await.unwrap() {
            InboxInsertOutcome::Created(row) => row,
            other => panic!("expected a fresh inbox row, got {other:?}"),
        };
        self.write_path(clock).fiscalize(&row).await
    }

    /// A sale through the ingress: the status and the code.
    async fn sale_by_the_ingress(&self, clock: &str, key: &str) -> (u16, String) {
        let cmd = serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "fiscal_number": FN,
            "command_type": "SELL",
            "idempotency_key": key,
            "cashier_id": CASHIER,
            "payload": {
                "direction": "SALE",
                "goods": [{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 2550,
                           "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
                "payments": [{"type": "CASH", "amount_kopecks": 2550}],
                "totals": {"sale_kopecks": 2550, "return_kopecks": 0}
            },
        }))
        .unwrap();
        let resp = handle_command(
            &cmd,
            FN,
            DriverId::new(DRIVER).unwrap(),
            Protocol::Rest,
            self.app.db(),
            self.app.db_secure(),
            self.write_path(clock).as_ref(),
        )
        .await;
        match resp.body {
            IngressBody::Error(e) => (resp.http_status, e.error_code),
            _ => (resp.http_status, "OK".into()),
        }
    }

    async fn exec(&self, sql: &str, value: &str) {
        let n = sqlx::query(sql)
            .bind(value)
            .bind(FN)
            .execute(self.app.db())
            .await
            .unwrap_or_else(|e| panic!("{sql} [{value}]: {e}"))
            .rows_affected();
        assert_eq!(n, 1, "{sql}");
    }

    /// The register's shift in `state`, in both places that hold it.
    async fn shift_in(&self, state: ShiftState) {
        for sql in [
            "UPDATE shifts SET state = ? WHERE fiscal_number = ?",
            "UPDATE node_state SET shift_state = ? WHERE fiscal_number = ?",
        ] {
            self.exec(sql, state.as_str()).await;
        }
    }

    async fn mode(&self, mode: NodeMode) {
        self.exec(
            "UPDATE node_state SET mode = ? WHERE fiscal_number = ?",
            mode.as_str(),
        )
        .await;
    }

    async fn session_opened_at(&self, ts: &str) {
        self.exec(
            "UPDATE offline_sessions SET opened_at = ? WHERE fiscal_number = ? AND state = 'OPEN'",
            ts,
        )
        .await;
    }

    /// Offline with codes in the pool, the session 36 h 01 s old at `CLOCK_PAST_24H`.
    async fn offline_for_36_hours(&self) {
        prro::admin::go_offline(self.app.db(), FN, "test")
            .await
            .unwrap();
        let codes: Vec<String> = (0..20).map(|i| format!("LAST-CODE-{i}")).collect();
        prro::admin::seed_dps_offline_codes(self.app.db(), FN, &codes)
            .await
            .unwrap();
        self.session_opened_at("2026-07-07T00:29:59Z").await;
    }

    /// What a refusal must leave as it was: documents, the next local number, free codes, sends.
    async fn ledger(&self) -> (i64, i64, i64, usize) {
        let one = |sql: &'static str| scalar(self.app.db(), sql);
        (
            one("SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?").await,
            one("SELECT next_lnd FROM node_state WHERE fiscal_number = ?").await,
            one("SELECT COUNT(*) FROM offline_codes \
                 WHERE fiscal_number = ? AND consumed_at IS NULL")
            .await,
            self.dps.call_count(),
        )
    }
}

async fn scalar(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

// ─── the table ───────────────────────────────────────────────────────────────

const DOCUMENTS: [&str; 6] = [
    "SELL",
    "RETURN",
    "SERVICE_IN",
    "SERVICE_OUT",
    "CASH_ADVANCE_EPZ",
    "SHIFT_OPEN",
];

/// A shift open online over a closed shift: no limit judges it, it is issued (pinned in
/// `after_a_time_limit_only_the_close_passes.rs`) — the one cell of the table not driven here.
const ISSUED: &str = "issued";

/// What `op` is told with every limit passed, written out by hand: the register's mode answers
/// first, then its shift, and a limit last.
fn told(op: &str, state: ShiftState, mode: NodeMode) -> &'static str {
    match mode {
        NodeMode::GoingOnline => "NODE_GOING_ONLINE",
        NodeMode::Blocked => "NODE_BLOCKED",
        NodeMode::StopMode => "NODE_STOP_MODE",
        NodeMode::CryptoDegraded => "NODE_CRYPTO_DEGRADED",
        NodeMode::Deregistered => "REGISTER_DEREGISTERED",
        NodeMode::Online => told_over(op, state, true),
        NodeMode::Offline | NodeMode::GoingOffline => told_over(op, state, false),
    }
}

fn told_over(op: &str, state: ShiftState, online: bool) -> &'static str {
    use ShiftState::*;
    match (op, state) {
        (_, Error) => "SHIFT_IN_ERROR",
        (_, RequiresManualReconciliation) => "SHIFT_MANUAL_RECON",
        // The 24 h limit never judges a shift open; the offline ones do, over a shift closed
        // offline too (the next shift beside it).
        ("SHIFT_OPEN", Closed) if online => ISSUED,
        ("SHIFT_OPEN", ClosingLocalPendingDrain) if online => "SHIFT_CLOSING_IN_FLIGHT",
        ("SHIFT_OPEN", Closed | ClosingLocalPendingDrain) => SESSION_36H,
        ("SHIFT_OPEN", _) => "SHIFT_ALREADY_OPEN",
        (_, Opened) => SHIFT_24H,
        (_, OpenedLocalPendingDrain) if online => "SHIFT_OPEN_PENDING_DRAIN",
        (_, OpenedLocalPendingDrain) => SHIFT_24H,
        (_, ClosingLocalPendingDrain) => "POST_LOCAL_CLOSE_SALE_REFUSED",
        (_, Created | Opening | Closing | Closed) => "NO_OPEN_SHIFT",
    }
}

/// Every shift state x node mode x document with the clock past the limits: the code of the
/// table, and nothing made — no document slips past a limit that was not judged.
#[tokio::test]
async fn past_the_limits_every_document_gets_the_registers_own_refusal_first() {
    let rig = opened_shift(&[], vec![]).await;
    rig.offline_for_36_hours().await;
    let mut wrong = Vec::new();
    let mut driven = 0;
    // DEREGISTERED last: no register leaves it.
    let (last, modes): (Vec<NodeMode>, Vec<NodeMode>) = NodeMode::ALL
        .iter()
        .copied()
        .partition(|m| *m == NodeMode::Deregistered);
    for mode in modes.into_iter().chain(last) {
        rig.mode(mode).await;
        for state in ShiftState::ALL.iter().copied() {
            rig.shift_in(state).await;
            for op in DOCUMENTS {
                let expected = told(op, state, mode);
                if expected == ISSUED {
                    continue;
                }
                let before = rig.ledger().await;
                let key = format!("{op}-{}-{}", state.as_str(), mode.as_str());
                let real = code_of(&rig.drive(CLOCK_PAST_24H, op, &key).await);
                if real != expected || rig.ledger().await != before {
                    wrong.push(format!("{key}: {real}, not {expected}"));
                }
                driven += 1;
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(driven, 8 * 9 * 6 - 1);
}

/// The 168 h limit of the month judges the next shift beside one closed offline, as the 36 h one
/// does (the table); inside both, this opening is `shift_detached.rs`'s.
#[tokio::test]
async fn past_168_hours_the_next_shift_is_not_opened_beside_a_closing_one() {
    let rig = opened_shift(&[], vec![]).await;
    rig.offline_for_36_hours().await;
    rig.session_opened_at("2026-07-08T12:00:00Z").await;
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, \
         closed_at) VALUES (randomblob(16), ?, 'CLOSED', '2026-07-01T00:00:00Z', \
         '2026-07-08T00:00:00Z')",
    )
    .bind(FN)
    .execute(rig.app.db())
    .await
    .unwrap();
    rig.shift_in(ShiftState::ClosingLocalPendingDrain).await;
    let open = rig.drive(CLOCK_PAST_24H, "SHIFT_OPEN", "open-2").await;
    assert_eq!(code_of(&open), MONTH_168H);
}

/// The tax service's last word is "not registered".
async fn suspected(rig: &Rig) {
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity) \
         VALUES ('node_state', ?, ?, 'WARNING')",
    )
    .bind(FN)
    .bind(READ_NOT_REGISTERED_EVENT)
    .execute(rig.app.db())
    .await
    .unwrap();
}

/// The tax service's last word is "not registered": that is the answer of an online register,
/// whatever the clock says. A register that works offline is judged as without it, limits included.
#[tokio::test]
async fn past_the_limits_a_standing_suspicion_answers_first() {
    let rig = opened_shift(&[], vec![]).await;
    rig.offline_for_36_hours().await;
    suspected(&rig).await;
    for mode in [NodeMode::Online, NodeMode::Offline] {
        rig.mode(mode).await;
        for state in [ShiftState::Opened, ShiftState::Closed] {
            rig.shift_in(state).await;
            let before = rig.ledger().await;
            let key = format!("s-{}-{}", mode.as_str(), state.as_str());
            let sale = rig.drive(CLOCK_PAST_24H, "SELL", &key).await;
            let expected = match mode {
                NodeMode::Online => "NODE_BLOCKED",
                _ => told("SELL", state, mode),
            };
            assert_eq!(code_of(&sale), expected, "{key}");
            assert_eq!(rig.ledger().await, before, "{key}");
        }
    }
}

/// The day after: the shift is closed by its Z, and a sale is told to open one — not that the
/// shift it closed yesterday is too long.
#[tokio::test]
async fn a_sale_on_a_shift_closed_yesterday_is_told_there_is_no_shift() {
    let rig = opened_shift(&["SFN-Z"], vec![receipt("SFN-Z")]).await;
    let z = rig.drive(CLOCK_FRESH, "Z_REPORT", "z").await;
    assert_eq!(state_of(&z), Some(DocState::Ack), "{z:?}");
    let sale = rig.sale_by_the_ingress(CLOCK_PAST_24H, "sale-1").await;
    assert_eq!(sale, (422, "NO_OPEN_SHIFT".to_string()));
}

// ─── a second close ──────────────────────────────────────────────────────────

/// The two closes over a shift closed already: `code`, and nothing made.
async fn a_second_close_is_refused(rig: &Rig, code: &str) {
    for op in ["Z_REPORT", "SHIFT_CLOSE"] {
        let before = rig.ledger().await;
        let again = rig.drive(CLOCK_FRESH, op, &format!("{op}-{code}")).await;
        assert_eq!(code_of(&again), code, "{op}");
        assert_eq!(rig.ledger().await, before, "{op}");
    }
}

/// A sale issued online and never confirmed rests `SENT`; the shift is closed offline over it, and
/// the link comes back. A second Z / SHIFT_CLOSE is told the shift is closing, and once the Z is
/// delivered — that there is no shift; never to wait for that sale's confirmation.
#[tokio::test]
async fn a_second_close_is_told_the_shift_is_closed_not_to_wait_for_its_receipt() {
    let no_answer = Err(DpsError::Transport("stub: no answer".into()));
    let rig = opened_shift(&["SFN-SALE"], vec![no_answer]).await;
    let sale = rig.drive(CLOCK_FRESH, "SELL", "sale").await;
    assert_eq!(state_of(&sale), Some(DocState::Sent), "{sale:?}");
    rig.offline_for_36_hours().await;
    let z = rig.drive(CLOCK_FRESH, "Z_REPORT", "z").await;
    assert_eq!(state_of(&z), Some(DocState::OfflineLocalAck), "{z:?}");

    a_second_close_is_refused(&rig, "SHIFT_CLOSING_IN_FLIGHT").await;
    rig.mode(NodeMode::Online).await;
    rig.shift_in(ShiftState::ClosingLocalPendingDrain).await;
    let op = "Z_REPORT";
    let online = rig.drive(CLOCK_FRESH, op, "z-online").await;
    assert_eq!(code_of(&online), "SHIFT_CLOSING_IN_FLIGHT");
    rig.shift_in(ShiftState::Closed).await;
    a_second_close_is_refused(&rig, "NO_OPEN_SHIFT").await;
    let waiting = scalar(
        rig.app.db(),
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'SELL' AND state = 'SENT'",
    )
    .await;
    assert_eq!(waiting, 1, "premise: the sale waited all the while");
}

/// Where the register issues nothing a second close is answered by the register's mode, as before.
#[tokio::test]
async fn on_a_stopped_register_a_second_close_is_answered_by_the_stop() {
    let rig = opened_shift(&["SFN-Z"], vec![receipt("SFN-Z")]).await;
    let z = rig.drive(CLOCK_FRESH, "Z_REPORT", "z").await;
    assert_eq!(state_of(&z), Some(DocState::Ack), "{z:?}");
    rig.mode(NodeMode::StopMode).await;
    a_second_close_is_refused(&rig, "NODE_STOP_MODE").await;
}

/// While the tax service says "not registered" a register that works offline issues documents, so a
/// second close there is told of the shift (in `GOING_OFFLINE` the gate over the sale that waits
/// `SENT` would say "wait"); an online one issues nothing and is told so.
#[tokio::test]
async fn under_a_suspicion_a_second_close_is_told_of_the_shift_only_offline() {
    let no_answer = Err(DpsError::Transport("stub: no answer".into()));
    let rig = opened_shift(&["SFN-SALE"], vec![no_answer]).await;
    let sale = rig.drive(CLOCK_FRESH, "SELL", "sale").await;
    assert_eq!(state_of(&sale), Some(DocState::Sent), "{sale:?}");
    rig.offline_for_36_hours().await;
    let z = rig.drive(CLOCK_FRESH, "Z_REPORT", "z").await;
    assert_eq!(state_of(&z), Some(DocState::OfflineLocalAck), "{z:?}");
    suspected(&rig).await;
    for mode in [NodeMode::Offline, NodeMode::GoingOffline] {
        rig.mode(mode).await;
        for (state, code) in [
            (
                ShiftState::ClosingLocalPendingDrain,
                "SHIFT_CLOSING_IN_FLIGHT",
            ),
            (ShiftState::Closed, "NO_OPEN_SHIFT"),
        ] {
            rig.shift_in(state).await;
            for op in ["Z_REPORT", "SHIFT_CLOSE"] {
                let before = rig.ledger().await;
                let key = format!("{op}-{}-{code}", mode.as_str());
                let again = rig.drive(CLOCK_FRESH, op, &key).await;
                assert_eq!(code_of(&again), code, "{key}");
                assert_eq!(rig.ledger().await, before, "{key}");
            }
        }
    }

    let rig = opened_shift(&["SFN-Z"], vec![receipt("SFN-Z")]).await;
    let z = rig.drive(CLOCK_FRESH, "Z_REPORT", "z").await;
    assert_eq!(state_of(&z), Some(DocState::Ack), "{z:?}");
    suspected(&rig).await;
    a_second_close_is_refused(&rig, "NODE_BLOCKED").await;
}
