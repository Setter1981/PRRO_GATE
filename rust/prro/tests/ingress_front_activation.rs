//! Hot add, the listener side: a listener front (`runtime::ingress::server::front`) starts
//! EMPTY — it answers exactly what a not-provisioned listener answers and holds no ingress
//! state — and can be brought up later, without rebinding the port or restarting the
//! service, by putting the real ingress router in its slot (`FrontActivator::activate`).
//!
//! Also pinned: the status route reads the signing key's validity from the registry in
//! force (`IngressState::registry`), so a registry published while the service runs shows
//! at the next request; without a registry it reports the date it was given.
//!
//! (Nothing activates a front after start in production yet: this is the plumbing.)

mod common;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tower::ServiceExt;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::{cert_valid_to_from_der, SigningSession};
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, node_state, operators as ops_repo};
use prro::runtime::bindings::{
    registry_channel, BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::seam::UnimplementedWritePath;
use prro::runtime::ingress::server::{
    front, router, unprovisioned_router, IngressState, FN_NOT_PROVISIONED, MAX_BODY_BYTES,
};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000031";
const CASHIER: &str = "test-cashier";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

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
    let db_path = dir.path().join("front.db");
    std::mem::forget(dir);
    let toml_text = cfg_toml(&db_path.display().to_string().replace('\\', "/"));
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
    App::boot(cfg).await.unwrap()
}

/// The end date of the fixture certificate — the key validity the registry carries.
fn key_end() -> DateTime<Utc> {
    cert_valid_to_from_der(FIXTURE_CERT_DER).expect("the fixture certificate has an end date")
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Loads every operator with the fixture certificate, valid until its own end date.
struct DatedLoader;
#[async_trait]
impl OperatorKeyLoader for DatedLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test_valid_until(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
            key_end(),
        );
        Ok(ctx)
    }
}

/// The register, its cashier and its runtime state in `app`.
async fn seed_register(app: &App) {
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
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .expect("seed node_state");
}

/// The registry built from `app`'s databases.
async fn registry_of(app: &App) -> Arc<BindingsRegistry> {
    let dps: Arc<dyn DpsChannel> = Arc::new(StubDpsChannel::new(Ok(ack("unused"))));
    Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &DatedLoader)
            .await
            .expect("build_from_db"),
    )
}

fn state(
    app: &App,
    registry: Option<RegistryHandle>,
    key_valid_to: Option<DateTime<Utc>>,
) -> IngressState {
    IngressState {
        main_pool: app.db().clone(),
        secure_pool: app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new("drv-test").unwrap(),
        protocol: Protocol::Rest,
        write_path: Arc::new(UnimplementedWritePath),
        key_valid_to,
        registry,
    }
}

fn request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn status_uri() -> String {
    format!("/v1/status/{FN}")
}

/// One request through (a clone of) `router` — what the server does per connection.
async fn call(router: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// One request through (a clone of) `router`; the body as raw bytes (not necessarily JSON).
async fn call_raw(router: &Router, req: Request<Body>) -> (StatusCode, axum::body::Bytes) {
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, bytes)
}

/// An error envelope without its per-response `request_id` (asserted present first).
fn without_request_id(mut body: Value) -> Value {
    let id = body
        .as_object_mut()
        .expect("a JSON object")
        .remove("request_id");
    assert!(
        id.as_ref().is_some_and(Value::is_string),
        "request_id: {id:?}"
    );
    body
}

/// 1. An empty front answers every route exactly as `unprovisioned_router` does for that
///    register.
#[tokio::test]
async fn an_empty_front_answers_like_an_unprovisioned_listener() {
    let (activator, front_router) = front(FN.to_string());
    assert!(!activator.is_active());
    let unprovisioned = unprovisioned_router(FN.to_string());

    for (method, uri, body) in [
        ("POST", "/v1/ingress/webcheck".to_string(), "{}"),
        ("GET", status_uri(), ""),
    ] {
        let (status, got) = call(&front_router, request(method, &uri, body)).await;
        let (want_status, want) = call(&unprovisioned, request(method, &uri, body)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}");
        assert_eq!(status, want_status, "{method} {uri}");
        assert_eq!(got["error_code"], FN_NOT_PROVISIONED, "{method} {uri}");
        assert_eq!(
            without_request_id(got),
            without_request_id(want),
            "{method} {uri}: the same body as a not-provisioned listener"
        );
    }
    assert!(!activator.is_active(), "requests do not activate a front");
}

/// 2. After `activate`, the same front router object serves the real routes.
#[tokio::test]
async fn activating_a_front_brings_up_the_same_router_object() {
    let app = boot_app().await;
    seed_register(&app).await;
    let (activator, front_router) = front(FN.to_string());

    let (status, before) = call(&front_router, request("GET", &status_uri(), "")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(before["error_code"], FN_NOT_PROVISIONED);
    assert!(!activator.is_active());

    activator.activate(state(&app, None, None));
    assert!(activator.is_active());

    let (status, after) = call(&front_router, request("GET", &status_uri(), "")).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after["fiscal_number"], FN);
    assert_eq!(after["node_mode"], "ONLINE");

    // The ingress route is reached too (its `:source` path parameter included).
    let (status, body) = call(
        &front_router,
        request("POST", "/v1/ingress/webcheck", "{not json"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error_code"], "MALFORMED_JSON");
}

/// 3. A front activated before its first request answers as `router(state)` does.
#[tokio::test]
async fn a_front_activated_before_its_first_request_answers_as_the_router() {
    let app = boot_app().await;
    seed_register(&app).await;
    let s = state(&app, None, Some(key_end()));
    let (activator, front_router) = front(FN.to_string());
    activator.activate(s.clone());
    let plain = router(s);

    let (status, via_front) = call(&front_router, request("GET", &status_uri(), "")).await;
    let (want_status, via_router) = call(&plain, request("GET", &status_uri(), "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(status, want_status);
    assert_eq!(via_front, via_router, "the status, field by field");

    for (method, uri, body) in [
        ("GET", "/v1/status/4000000999".to_string(), ""),
        ("POST", "/v1/ingress/evil".to_string(), "{}"),
        ("POST", "/v1/ingress/webcheck".to_string(), "{not json"),
    ] {
        let (status, got) = call(&front_router, request(method, &uri, body)).await;
        let (want_status, want) = call(&plain, request(method, &uri, body)).await;
        assert_eq!(status, want_status, "{method} {uri}");
        assert_eq!(
            without_request_id(got),
            without_request_id(want),
            "{method} {uri}"
        );
    }
}

/// 4. With a registry, the status's `key_valid_to` is the one of the registry in force: a
///    registry published later shows at the next request, without rebuilding the router.
#[tokio::test]
async fn the_status_reads_the_key_validity_from_the_registry_in_force() {
    let app = boot_app().await;
    seed_register(&app).await;
    // A registry without the register's binding (built from an empty gateway).
    let empty = registry_of(&boot_app().await).await;
    assert!(empty.get(FN).is_none());
    let (publisher, live) = registry_channel(empty);

    // The field taken at setup says otherwise; with a registry it is not what is reported.
    let snapshot = DateTime::parse_from_rfc3339("2001-02-03T04:05:06Z")
        .unwrap()
        .with_timezone(&Utc);
    let (activator, front_router) = front(FN.to_string());
    activator.activate(state(&app, Some(live), Some(snapshot)));

    let (status, body) = call(&front_router, request("GET", &status_uri(), "")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["key_valid_to"].is_null(),
        "no binding in force: {body}"
    );

    let with_register = registry_of(&app).await;
    assert!(with_register.get(FN).is_some(), "the register's key loaded");
    publisher.publish(with_register);

    let (status, body) = call(&front_router, request("GET", &status_uri(), "")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["key_valid_to"], rfc3339(key_end()));
}

/// 5. Without a registry, the status reports the `key_valid_to` it was given.
#[tokio::test]
async fn without_a_registry_the_status_reports_the_date_it_was_given() {
    let app = boot_app().await;
    seed_register(&app).await;
    let given = DateTime::parse_from_rfc3339("2031-05-06T07:08:09Z")
        .unwrap()
        .with_timezone(&Utc);
    let (activator, front_router) = front(FN.to_string());
    activator.activate(state(&app, None, Some(given)));

    let (status, body) = call(&front_router, request("GET", &status_uri(), "")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["key_valid_to"], rfc3339(given));
}

/// The body limit is a layer of the inner router; the front wraps it in an outer router.
/// The limit still applies through an active front, with the router's own refusal.
#[tokio::test]
async fn an_oversized_body_is_refused_through_an_active_front_exactly_as_by_the_router() {
    let app = boot_app().await;
    seed_register(&app).await;
    let s = state(&app, None, None);
    let (activator, front_router) = front(FN.to_string());
    activator.activate(s.clone());
    let plain = router(s);

    let big = "x".repeat(MAX_BODY_BYTES + 1);
    let (status, via_front) =
        call_raw(&front_router, request("POST", "/v1/ingress/webcheck", &big)).await;
    let (want_status, via_router) =
        call_raw(&plain, request("POST", "/v1/ingress/webcheck", &big)).await;
    assert!(
        !status.is_success(),
        "an oversized body is refused: {status}"
    );
    assert_eq!(status, want_status, "the same refusal as the router");
    assert_eq!(via_front, via_router, "the same body as the router");
}

/// A POST through an active front reaches the ingress handler (not only the status route):
/// an unknown source gets the handler's own answer, as through the plain router.
#[tokio::test]
async fn an_ingress_post_through_an_active_front_reaches_the_ingress_handler() {
    let app = boot_app().await;
    seed_register(&app).await;
    let s = state(&app, None, None);
    let (activator, front_router) = front(FN.to_string());
    activator.activate(s.clone());
    let plain = router(s);

    let uri = "/v1/ingress/no-such-source";
    let (status, via_front) = call(&front_router, request("POST", uri, "{}")).await;
    let (want_status, via_router) = call(&plain, request("POST", uri, "{}")).await;
    assert_eq!(status, want_status, "{via_front}");
    assert_eq!(via_front["error_code"], via_router["error_code"]);
    assert_eq!(via_front["error_code"], "UNKNOWN_SOURCE", "{via_front}");
}
