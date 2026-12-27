//! Item 5b (operator decision 2026-12-13) — an OFFLINE `SHIFT_OPEN` by a cashier whose
//! shift is open on ANOTHER register of this gateway is refused locally, row-less, before
//! anything is minted: `422 CASHIER_SHIFT_OPEN_ELSEWHERE`, the other register's number in
//! the answer's own field, a WARNING audit row.  Offline the tax service would refuse it
//! only at the drain (`-2` "this key opens a shift on another device fn <N>"), taking the
//! session's receipts with it.  Online nothing changes: the tax service decides.
//!
//! Two registers on one gateway, driven through the REAL ingress core; only the tax service
//! is simulated (it accepts everything — a refusal here can only be the gateway's).

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;

/// Invented register numbers (the ones the neighbouring two-register matrix uses).
const FN_A: &str = "4000000042";
const FN_B: &str = "4000000099";
const CASHIER: &str = "test-cashier";
const OTHER_CASHIER: &str = "other-cashier";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ── the simulated tax service: accepts every send ────────────────────────────

struct AcceptingDps {
    sends: AtomicUsize,
}

#[async_trait]
impl DpsChannel for AcceptingDps {
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }

    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("DPS-SFN-{n}"),
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    async fn last_chk(&self, _f: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        let n = self.sends.load(Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("DPS-SFN-{}", n.saturating_sub(1)),
            id_sign: vec![],
            data_sign: vec![0xA0u8.wrapping_add(n as u8); 64],
        })
    }

    async fn ping(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: "PING".into(),
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    async fn status_rro(&self, _f: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: false,
            online: true,
            last_signer: "test".into(),
        })
    }

    async fn info_rro(&self, _f: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Internal("test: info_rro not scripted".into()))
    }

    async fn ask_offline_codes(&self, _e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal(
            "test: ask_offline_codes not scripted".into(),
        ))
    }
}

// ── two registers on one gateway ─────────────────────────────────────────────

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

struct Gateway {
    app: App,
    wp: Arc<dyn WritePathEntry>,
}

/// Register A's cashier is always [`CASHIER`]; register B's is `cashier_b`.
async fn gateway(cashier_b: &str) -> Gateway {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("busy.db");
    std::mem::forget(dir);
    let db_path = db_path.display().to_string().replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
         secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8444\"\n"
    );
    let app = App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap();
    for (fiscal_number, cashier) in [(FN_A, CASHIER), (FN_B, cashier_b)] {
        fn_cfg::insert(
            app.db(),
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
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: cashier.to_string(),
                fiscal_number: fiscal_number.into(),
                name: "Cashier".into(),
                key_path: format!("/tmp/k-{fiscal_number}.dat"),
                key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
            },
        )
        .await
        .expect("seed operator");
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), fiscal_number)
            .await
            .expect("bootstrap FN defaults");
        sqlx::query(
            "INSERT INTO node_state \
             (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
              backend_profile_id, transport_profile_id) \
             VALUES (?, ?, ?, NULL, 1, 'b', 't')",
        )
        .bind(fiscal_number)
        .bind(NodeMode::Online.as_str())
        .bind(ShiftState::Closed.as_str())
        .execute(app.db())
        .await
        .unwrap();
    }
    let dps: Arc<dyn DpsChannel> = Arc::new(AcceptingDps {
        sends: AtomicUsize::new(0),
    });
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("build_from_db");
    let wp = production_write_path(app.clone(), Arc::new(registry));
    Gateway { app, wp }
}

/// Register A goes OFFLINE (the live door) with offline codes.
async fn a_offline(g: &Gateway) {
    prro::admin::go_offline(g.app.db(), FN_A, "test: A offline")
        .await
        .expect("GO_OFFLINE A");
    let codes: Vec<String> = (0..10).map(|j| format!("BUSY-A-{j}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN_A, &codes)
        .await
        .expect("seed offline codes A");
}

struct Answer {
    status: u16,
    code: String,
    other: Option<String>,
}

async fn drive(
    g: &Gateway,
    fiscal_number: &str,
    cashier: &str,
    command: &str,
    idem: &str,
) -> Answer {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{fiscal_number}","command_type":"{command}","idempotency_key":"{idem}","cashier_id":"{cashier}","department":null,"return_check_number":null,"payload":{{"direction":"SALE","totals":{{"sale_kopecks":0,"return_kopecks":0}}}}}}"#
    );
    let cmd: CanonicalCommand = serde_json::from_str(&body).expect("parse wire command");
    let resp = handle_command(
        &cmd,
        fiscal_number,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        &*g.wp,
    )
    .await;
    let answer = match resp.body {
        IngressBody::Success(cr) => Answer {
            status: resp.http_status,
            code: cr.document_state,
            other: None,
        },
        IngressBody::Error(er) => Answer {
            status: resp.http_status,
            code: er.error_code,
            other: er.other_fiscal_number,
        },
        IngressBody::XReport(_) => unreachable!("no X-report is driven here"),
    };
    eprintln!(
        "TRACE {fiscal_number} {command} {idem} -> {} {}",
        answer.status, answer.code
    );
    answer
}

/// Everything an offline open could have minted on a register: (documents, next lnd,
/// consumed offline codes, offline-session boundary documents).
async fn footprint(pool: &SqlitePool, fiscal_number: &str) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT \
           (SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?1), \
           (SELECT next_lnd FROM node_state WHERE fiscal_number = ?1), \
           (SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ?1 AND consumed_at IS NOT NULL), \
           (SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?1 \
              AND doc_type IN ('OFFLINE_SESSION_BEGIN', 'OFFLINE_SESSION_END'))",
    )
    .bind(fiscal_number)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn shift_state(pool: &SqlitePool, fiscal_number: &str) -> String {
    sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
        .bind(fiscal_number)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Force register B's active shift into `state` (row and projection alike).
async fn set_b_shift_state(pool: &SqlitePool, state: &str) {
    sqlx::query(
        "UPDATE shifts SET state = ?1 WHERE shift_id = \
           (SELECT current_shift_id FROM node_state WHERE fiscal_number = ?2)",
    )
    .bind(state)
    .bind(FN_B)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE node_state SET shift_state = ? WHERE fiscal_number = ?")
        .bind(state)
        .bind(FN_B)
        .execute(pool)
        .await
        .unwrap();
}

/// The cashier's shift is open on B; A (offline) cannot open one: refused with B's number,
/// nothing minted on A, B untouched, a WARNING audit row with B's number; a replay of the
/// same request answers from the inbox and still mints nothing.
#[tokio::test]
async fn offline_open_is_refused_while_the_cashiers_shift_is_open_elsewhere() {
    let g = gateway(CASHIER).await;
    let pool = g.app.db();
    assert_eq!(
        drive(&g, FN_B, CASHIER, "SHIFT_OPEN", "b-open").await.code,
        "ACK"
    );
    a_offline(&g).await;
    let a_before = footprint(pool, FN_A).await;
    let b_before = footprint(pool, FN_B).await;

    let refused = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
    assert_eq!(
        (refused.status, refused.code.as_str()),
        (422, "CASHIER_SHIFT_OPEN_ELSEWHERE")
    );
    assert_eq!(refused.other.as_deref(), Some(FN_B));
    assert_eq!(footprint(pool, FN_A).await, a_before, "nothing minted on A");
    assert_eq!(shift_state(pool, FN_A).await, "CLOSED");
    assert_eq!(footprint(pool, FN_B).await, b_before, "B untouched");
    assert_eq!(shift_state(pool, FN_B).await, "OPENED");

    let (severity, payload): (String, String) = sqlx::query_as(
        "SELECT severity, event_payload_json FROM audit_log \
         WHERE event_type = 'INLINE_CASHIER_SHIFT_OPEN_ELSEWHERE'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(severity, "WARNING");
    assert!(payload.contains(&format!("\"other_fiscal_number\":\"{FN_B}\"")));

    let replay = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
    assert_ne!(replay.status, 200);
    assert_eq!(replay.code, "INBOX_REJECTED");
    assert_eq!(footprint(pool, FN_A).await, a_before);
}

/// Once B's shift is closed with a Z, the same offline open on A goes through.
#[tokio::test]
async fn offline_open_is_allowed_after_the_other_shift_is_closed_with_z() {
    let g = gateway(CASHIER).await;
    assert_eq!(
        drive(&g, FN_B, CASHIER, "SHIFT_OPEN", "b-open").await.code,
        "ACK"
    );
    assert_eq!(
        drive(&g, FN_B, CASHIER, "Z_REPORT", "b-z").await.code,
        "ACK"
    );
    a_offline(&g).await;
    let opened = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
    assert_eq!(
        (opened.status, opened.code.as_str()),
        (200, "OFFLINE_LOCAL_ACK")
    );
    assert_eq!(
        shift_state(g.app.db(), FN_A).await,
        "OPENED_LOCAL_PENDING_DRAIN"
    );
}

/// bd `PRRO_GATE-6ax5` — the shift of a register the tax service no longer holds stays open for
/// ever: it is not "open elsewhere". Its cashier opens on the next register offline and closes
/// there; the deregistered one changes in nothing and refuses for good.
#[tokio::test]
async fn a_shift_left_open_on_a_deregistered_register_is_not_open_elsewhere() {
    let g = gateway(CASHIER).await;
    let pool = g.app.db();
    assert_eq!(
        drive(&g, FN_B, CASHIER, "SHIFT_OPEN", "b-open").await.code,
        "ACK"
    );
    {
        use prro::services::deregistered::{deregister_tx, Deregistration};
        let (_reconcile, gate) = g.app.deregistration_gates(FN_B).await;
        let done = prro::db::tx::with_immediate(pool, move |tx| {
            Box::pin(async move {
                let readings = [serde_json::json!({ "code": -13 })];
                deregister_tx(tx, &gate, FN_B, &readings, None).await
            })
        })
        .await
        .unwrap();
        assert!(matches!(done, Deregistration::Moved { .. }));
    }
    let b_before = footprint(pool, FN_B).await;

    a_offline(&g).await;
    let opened = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
    assert_eq!(
        (opened.status, opened.code.as_str()),
        (200, "OFFLINE_LOCAL_ACK")
    );
    let closed = drive(&g, FN_A, CASHIER, "Z_REPORT", "a-z").await;
    assert_eq!(closed.code, "OFFLINE_LOCAL_ACK");

    let dead = drive(&g, FN_B, CASHIER, "Z_REPORT", "b-z").await;
    assert_eq!(
        (dead.status, dead.code.as_str()),
        (422, "REGISTER_DEREGISTERED")
    );
    assert_eq!(footprint(pool, FN_B).await, b_before);
    assert_eq!(shift_state(pool, FN_B).await, "OPENED");
}

/// Another cashier's shift open on B does not stop this cashier opening offline on A.
#[tokio::test]
async fn offline_open_is_allowed_when_another_cashiers_shift_is_open_elsewhere() {
    let g = gateway(OTHER_CASHIER).await;
    assert_eq!(
        drive(&g, FN_B, OTHER_CASHIER, "SHIFT_OPEN", "b-open")
            .await
            .code,
        "ACK"
    );
    a_offline(&g).await;
    let opened = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
    assert_eq!(
        (opened.status, opened.code.as_str()),
        (200, "OFFLINE_LOCAL_ACK")
    );
}

/// Every "active" state of B's shift refuses the offline open on A; created-never-opened,
/// CLOSED and ERROR do not.
#[tokio::test]
async fn each_active_state_of_the_other_shift_refuses_and_the_inactive_ones_do_not() {
    let active = [
        "OPENING",
        "OPENED",
        "OPENED_LOCAL_PENDING_DRAIN",
        "CLOSING",
        "CLOSING_LOCAL_PENDING_DRAIN",
        "REQUIRES_MANUAL_RECONCILIATION",
    ];
    for state in active {
        let g = gateway(CASHIER).await;
        assert_eq!(
            drive(&g, FN_B, CASHIER, "SHIFT_OPEN", "b-open").await.code,
            "ACK"
        );
        set_b_shift_state(g.app.db(), state).await;
        a_offline(&g).await;
        let refused = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
        assert_eq!(
            refused.code, "CASHIER_SHIFT_OPEN_ELSEWHERE",
            "B's shift {state} is active"
        );
    }
    for state in ["CREATED", "CLOSED", "ERROR"] {
        let g = gateway(CASHIER).await;
        assert_eq!(
            drive(&g, FN_B, CASHIER, "SHIFT_OPEN", "b-open").await.code,
            "ACK"
        );
        set_b_shift_state(g.app.db(), state).await;
        a_offline(&g).await;
        let opened = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
        assert_eq!(
            opened.code, "OFFLINE_LOCAL_ACK",
            "B's shift {state} is not active"
        );
    }
}

/// Online nothing changes: the open goes to the tax service (here it accepts).
#[tokio::test]
async fn online_open_is_not_checked_locally() {
    let g = gateway(CASHIER).await;
    assert_eq!(
        drive(&g, FN_B, CASHIER, "SHIFT_OPEN", "b-open").await.code,
        "ACK"
    );
    let opened = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
    assert_eq!((opened.status, opened.code.as_str()), (200, "ACK"));
}

/// The register's OWN active shift keeps today's refusal and code, even while the cashier's
/// shift is also open on another register.
#[tokio::test]
async fn a_registers_own_open_shift_keeps_shift_already_open() {
    let g = gateway(CASHIER).await;
    a_offline(&g).await;
    let opened = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open").await;
    assert_eq!(opened.code, "OFFLINE_LOCAL_ACK");
    assert_eq!(
        drive(&g, FN_B, CASHIER, "SHIFT_OPEN", "b-open").await.code,
        "ACK"
    );
    let again = drive(&g, FN_A, CASHIER, "SHIFT_OPEN", "a-open-2").await;
    assert_eq!(again.code, "SHIFT_ALREADY_OPEN");
}
