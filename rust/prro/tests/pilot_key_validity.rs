//! Pilot P0 — the signing key's validity is checked when a shift is opened
//! (operator ruling 2026-12-06; the rule and its numbers are WebCheck's, see
//! `services::write_path::key_validity`).
//!
//! Pinned here, through the production inline write path with an injected clock:
//!   - a `SHIFT_OPEN` whose key outlives the 36-hour margin opens the shift;
//!   - at exactly the margin, and with an expired key, it is refused
//!     `OPERATOR_KEY_EXPIRING` BEFORE anything is minted: no document, no shift, no local
//!     number consumed, one audit row, the inbox row terminal;
//!   - a session without a certificate date (a test stand-in) is not gated;
//!   - a production session reads the date from the certificate itself;
//!   - `GET /v1/status/:fn` reports the end date and warns below 15 days.
//!
//! The boundaries of the rule are unit-tested next to the rule; these tests prove the
//! wiring. Harness mirrors `t3_time_budgets.rs`.

mod common;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Timelike, Utc};
use sha2::{Digest, Sha256};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::{cert_valid_to_from_der, SigningSession};
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DriverId, RequestId};
use prro::db::repositories::ingress_inbox::{
    self as inbox, InboxInsertOutcome, InboxRow, NewInboxEntry,
};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::time_budget::FixedClock;
use prro::services::write_path::key_validity::MIN_KEY_VALIDITY_AT_SHIFT_OPEN_MINUTES;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;
use tower::ServiceExt;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000019";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

/// The injected "now" of every case.
const NOW: &str = "2026-12-06T10:00:00Z";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&Utc)
}

fn margin() -> Duration {
    Duration::minutes(MIN_KEY_VALIDITY_AT_SHIFT_OPEN_MINUTES)
}

/// A key loader whose sessions carry the given certificate end date (`None` = the plain
/// test stand-in session, which carries no date at all).
struct LoaderValidUntil(Option<DateTime<Utc>>);

#[async_trait]
impl OperatorKeyLoader for LoaderValidUntil {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = det_signing_ctx_for(operator_id);
        ctx.session = match self.0 {
            Some(valid_to) => SigningSession::new_for_test_valid_until(
                operator_id.to_string(),
                [7u8; 32],
                FIXTURE_CERT_DER.to_vec(),
                valid_to,
            ),
            None => SigningSession::new_for_test(
                operator_id.to_string(),
                [7u8; 32],
                FIXTURE_CERT_DER.to_vec(),
            ),
        };
        Ok(ctx)
    }
}

async fn boot_app() -> App {
    boot_app_with_listener(None).await
}

/// `listener_port`: also configure a REST listener for [`FN`] on that loopback port.
async fn boot_app_with_listener(listener_port: Option<u16>) -> App {
    let listener = match listener_port {
        Some(port) => format!(
            r#"
[[listeners]]
type = "rest_http"
port = {port}
driver_id = "{DRIVER}"
fn = "{FN}"
listen_addr = "127.0.0.1"
"#
        ),
        None => String::new(),
    };
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("p0_key_validity.db");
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
{listener}"#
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

/// An app with one FN, one operator whose key ends at `valid_to`, a closed shift, and the
/// production write path reading the injected clock.
async fn stand(valid_to: Option<DateTime<Utc>>) -> (App, Arc<dyn WritePathEntry>) {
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
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))])
            .with_last_chk_queue(vec![Ok(kvt1("DPS-SFN-OPEN"))]),
    );
    let registry = BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        dps,
        &LoaderValidUntil(valid_to),
    )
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
    let write_path = production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(NOW)),
    );
    (app, write_path)
}

async fn open_shift(
    wp: &dyn WritePathEntry,
    pool: &SqlitePool,
) -> (Result<FiscalOutcome, FiscalError>, [u8; 16]) {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(SHIFT_OPEN_PAYLOAD.as_bytes()).into();
    let e = NewInboxEntry {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: "SHIFT_OPEN".into(),
        idempotency_key: "idem-p0-OPEN".into(),
        payload_json: SHIFT_OPEN_PAYLOAD.into(),
        payload_sha256_canonical,
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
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

/// Everything a refusal must leave behind — and everything it must not.
async fn assert_refused_and_nothing_minted(
    app: &App,
    res: Result<FiscalOutcome, FiscalError>,
    request_id: [u8; 16],
) {
    match res {
        Err(FiscalError::ShiftGuardRefused { code, .. }) => {
            assert_eq!(code, "OPERATOR_KEY_EXPIRING")
        }
        other => panic!("expected ShiftGuardRefused(OPERATOR_KEY_EXPIRING), got {other:?}"),
    }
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
    assert_eq!(
        count(
            app.db(),
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'SHIFT_OPEN_REFUSED_KEY_EXPIRING'"
        )
        .await,
        1,
        "exactly one audit row"
    );
    let payload: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log \
         WHERE event_type = 'SHIFT_OPEN_REFUSED_KEY_EXPIRING'",
    )
    .fetch_one(app.db())
    .await
    .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["code"], "OPERATOR_KEY_EXPIRING");
    assert_eq!(payload["fiscal_number"], FN);
    assert_eq!(payload["operation_type"], "SHIFT_OPEN");
    let status: String =
        sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE request_id = ?")
            .bind(&request_id[..])
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(status, "REJECTED", "the inbox row is terminal");
}

#[tokio::test]
async fn shift_opens_when_the_key_outlives_the_margin() {
    let (app, wp) = stand(Some(now() + margin() + Duration::minutes(1))).await;
    let (res, _) = open_shift(&*wp, app.db()).await;
    let out = res.expect("36 h + 1 min of validity left: the shift opens");
    assert_eq!(out.document_state, DocState::Ack);
    assert_eq!(
        count(
            app.db(),
            "SELECT COUNT(*) FROM shifts WHERE state = 'OPENED'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            app.db(),
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'SHIFT_OPEN_REFUSED_KEY_EXPIRING'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn shift_open_is_refused_at_exactly_the_margin() {
    let (app, wp) = stand(Some(now() + margin())).await;
    let (res, request_id) = open_shift(&*wp, app.db()).await;
    assert_refused_and_nothing_minted(&app, res, request_id).await;
}

#[tokio::test]
async fn shift_open_is_refused_with_an_expired_key() {
    let (app, wp) = stand(Some(now() - Duration::days(1))).await;
    let (res, request_id) = open_shift(&*wp, app.db()).await;
    assert_refused_and_nothing_minted(&app, res, request_id).await;
}

/// The plain test stand-in session carries no date and is not gated — which is what keeps
/// every other test in the suite independent of the calendar.
#[tokio::test]
async fn a_session_without_a_certificate_date_is_not_gated() {
    let (app, wp) = stand(None).await;
    let (res, _) = open_shift(&*wp, app.db()).await;
    assert_eq!(
        res.expect("no date: not gated").document_state,
        DocState::Ack
    );
}

/// The date a PRODUCTION session carries comes from the certificate, and a certificate
/// that cannot be read yields no date (the production constructors turn that into a failed
/// key load).
#[test]
fn the_end_date_is_read_from_the_certificate() {
    let valid_to = cert_valid_to_from_der(FIXTURE_CERT_DER).expect("the fixture cert parses");
    let fields = prro_crypto::cms::envelope::parse_cert_basic_fields(FIXTURE_CERT_DER)
        .expect("fixture cert fields");
    assert_eq!(
        valid_to.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        fields.valid_to,
        "the session date is the certificate's notAfter"
    );
    assert!(
        valid_to > DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z").unwrap(),
        "a real date, not an epoch default: {valid_to}"
    );

    assert_eq!(cert_valid_to_from_der(b""), None);
    assert_eq!(cert_valid_to_from_der(b"not a certificate"), None);
    let mut truncated = FIXTURE_CERT_DER.to_vec();
    truncated.truncate(40);
    assert_eq!(cert_valid_to_from_der(&truncated), None);
}

/// The stand-in constructor never derives a date from its certificate bytes, even when
/// they parse — otherwise 30-odd existing tests would start depending on the calendar.
#[test]
fn the_test_constructor_carries_no_date_and_the_explicit_one_carries_its_own() {
    let plain = SigningSession::new_for_test("op".into(), [7u8; 32], FIXTURE_CERT_DER.to_vec());
    assert_eq!(plain.cert_valid_to(), None);

    let until = now() + Duration::days(400);
    let dated = SigningSession::new_for_test_valid_until(
        "op".into(),
        [7u8; 32],
        FIXTURE_CERT_DER.to_vec(),
        until,
    );
    assert_eq!(dated.cert_valid_to(), Some(until));
}

/// `GET /v1/status/:fn` with the given key end date; returns the parsed body.
async fn status_with_key(valid_to: Option<DateTime<Utc>>) -> serde_json::Value {
    let (app, wp) = stand(None).await;
    let state = IngressState {
        main_pool: app.db().clone(),
        secure_pool: app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: wp,
        key_valid_to: valid_to,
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
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// The status route reads the wall clock, so the cases sit a full day away from the
/// 15-day boundary; the boundary itself is unit-tested next to the rule.
#[tokio::test]
async fn status_reports_the_key_end_date_and_warns_below_15_days() {
    let soon = (Utc::now() + Duration::days(14))
        .with_nanosecond(0)
        .unwrap();
    let body = status_with_key(Some(soon)).await;
    assert_eq!(
        body["key_valid_to"],
        soon.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    assert_eq!(body["key_expiry_warning"], true, "14 days left: warn");

    let later = (Utc::now() + Duration::days(16))
        .with_nanosecond(0)
        .unwrap();
    let body = status_with_key(Some(later)).await;
    assert_eq!(
        body["key_valid_to"],
        later.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    assert_eq!(
        body["key_expiry_warning"], false,
        "16 days left: no warning"
    );

    let expired = (Utc::now() - Duration::days(1)).with_nanosecond(0).unwrap();
    let body = status_with_key(Some(expired)).await;
    assert_eq!(body["key_expiry_warning"], true, "an expired key warns");

    let body = status_with_key(None).await;
    assert!(body["key_valid_to"].is_null(), "no key loaded: null");
    assert_eq!(body["key_expiry_warning"], false);
    // The fields are additive: everything the route reported before is still there.
    assert_eq!(body["fiscal_number"], FN);
    assert_eq!(body["shift_state"], "CLOSED");
}

/// A loopback port reserved for the rest of this test process.
///
/// The supervisor binds the ingress port itself, from the config, after this returns. Picking a
/// port with a listener and dropping it left a window in which another test could take it (the
/// boot then fails `RS-2 ingress bind …: Address already in use`). The reservation is a socket
/// bound with `SO_REUSEADDR` and never listening: the kernel hands the port to no other port-0
/// bind, while the supervisor's own bind (also `SO_REUSEADDR`) and `listen` still succeed on it.
fn reserved_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    // Held, not listening, until the test process exits.
    std::mem::forget(socket);
    port
}

/// End to end through the supervisor: the date the status route reports is the one the
/// key loader read for THIS register's key — not a value a test put into the route's state.
#[tokio::test]
async fn the_running_service_reports_the_loaded_keys_end_date() {
    let port = reserved_port();
    let app = boot_app_with_listener(Some(port)).await;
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
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .expect("seed the D1 cash slot the listener preflight needs");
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

    let valid_to = (Utc::now() + Duration::days(10))
        .with_nanosecond(0)
        .unwrap();
    let dps: Arc<dyn DpsChannel> = Arc::new(StubDpsChannel::with_queue(vec![]));
    let registry = Arc::new(
        BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            dps,
            &LoaderValidUntil(Some(valid_to)),
        )
        .await
        .expect("build_from_db"),
    );

    // The supervisor future is not `Send`: it runs beside the client on this task.
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = prro::runtime::supervisor::run_with_registry(app, registry, async {
        let _ = stop_rx.await;
    });
    let client = async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut sock = None;
        for _ in 0..100 {
            match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                Ok(c) => {
                    sock = Some(c);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            }
        }
        let mut sock = sock.expect("the listener must accept connections");
        sock.write_all(
            format!("GET /v1/status/{FN} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut out = Vec::new();
        sock.read_to_end(&mut out).await.unwrap();
        stop_tx.send(()).expect("signal shutdown");
        String::from_utf8_lossy(&out).into_owned()
    };
    let (res, response) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(server, client)
    })
    .await
    .expect("supervisor must not hang");
    assert!(
        res.is_ok(),
        "the supervisor ran and stopped cleanly: {res:?}"
    );

    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let body = response.split("\r\n\r\n").nth(1).expect("a body");
    let json: serde_json::Value =
        serde_json::from_str(body.trim()).unwrap_or_else(|e| panic!("status json ({e}): {body}"));
    assert_eq!(
        json["key_valid_to"],
        valid_to.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "the end date of the key the loader gave this register"
    );
    assert_eq!(json["key_expiry_warning"], true, "10 days left: warn");
}

/// The refusal is the operator's to fix (renew the key), so it is a 422 like the other
/// shift-guard refusals — not a 5xx that a POS would retry.
#[test]
fn the_refusal_is_a_422() {
    assert_eq!(
        prro::runtime::ingress::handler::http_status_for_error_code("OPERATOR_KEY_EXPIRING"),
        422
    );
}
