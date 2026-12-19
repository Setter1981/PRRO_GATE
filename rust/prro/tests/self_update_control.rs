//! Self-update U1 — `prro admin update …` through the service's control channel
//! (`POST /v1/update`): the same key / browser / body refusals as `/v1/action`, and the
//! answers of the service's own update controller (the one the admin page calls).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use prro::app::App;
use prro::config::{AppConfig, UpdatesCfg};
use prro::operator_actions::{ActionReport, ActionRunner};
use prro::runtime::control::{self, ControlState, KEY_HEADER, UPDATE_PATH};
use prro::update::apply::Layout;
use prro::update::controller::UpdateController;
use prro::update::Trust;

const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

async fn stand(dir: &std::path::Path, with_updates: bool) -> (App, axum::Router) {
    let db = dir.join("main.db").display().to_string();
    let cfg = AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
         secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n"
    ))
    .unwrap();
    let app = App::boot(cfg.clone()).await.unwrap();
    let controller = UpdateController::new(
        UpdatesCfg::default(),
        Layout {
            exe: dir.join("prro"),
            staging_dir: dir.join("updates"),
            db_path: cfg.database.db_path.clone(),
            secure_db_path: cfg.database.secure_db_path.clone(),
        },
        Trust::production(),
        dir.join("prro.toml"),
    );
    let runner = Arc::new(ActionRunner::command_line(app.clone()));
    // What the supervisor attaches when the service runs.
    controller.attach(
        Arc::new(prro::update::controller::ServiceProbe::new(&app, &runner)),
        app.db().clone(),
    );
    let state = ControlState::new(runner, KEY, app.db().clone())
        .with_updates(with_updates.then_some(controller));
    (app, control::router(state))
}

async fn post(
    router: &axum::Router,
    key: Option<&str>,
    origin: bool,
    body: &str,
) -> (StatusCode, String) {
    let mut req = Request::post(UPDATE_PATH).header("content-type", "application/json");
    if let Some(k) = key {
        req = req.header(KEY_HEADER, k);
    }
    if origin {
        req = req.header("origin", "http://evil.example");
    }
    let resp = router
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn report(body: &str) -> ActionReport {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"))
}

#[tokio::test]
async fn update_commands_are_answered_by_the_services_controller() {
    let dir = tempfile::tempdir().unwrap();
    let (app, router) = stand(dir.path(), true).await;

    let (status, body) = post(&router, Some(KEY), false, r#"{"command":"status"}"#).await;
    assert_eq!(status, StatusCode::OK);
    let r = report(&body);
    assert_eq!(r.exit_code, 0);
    assert!(
        r.stdout
            .iter()
            .any(|l| l == &format!("running_version={}", prro::update::RUNNING_VERSION)),
        "{r:?}"
    );
    assert!(r.stdout.iter().any(|l| l == "enabled=false"), "{r:?}");

    // Nothing staged: the rules are not even reached; "not now" is exit 75.
    let r = report(
        &post(&router, Some(KEY), false, r#"{"command":"install"}"#)
            .await
            .1,
    );
    assert_eq!(r.exit_code, 75, "{r:?}");
    assert!(r.stderr[0].contains("nothing is staged"), "{r:?}");

    // Updates are off: a check does nothing and says so.
    let r = report(
        &post(&router, Some(KEY), false, r#"{"command":"check"}"#)
            .await
            .1,
    );
    assert_eq!(r.exit_code, 69, "{r:?}");
    assert!(r.stderr[0].contains("disabled"), "{r:?}");

    let audited: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'OPERATOR_ACTION' AND entity_type = 'update'",
    )
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(audited, 3);
}

#[tokio::test]
async fn the_update_route_refuses_like_the_action_route() {
    let dir = tempfile::tempdir().unwrap();
    let (app, router) = stand(dir.path(), true).await;
    assert_eq!(
        post(&router, None, false, r#"{"command":"status"}"#)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&router, Some("wrong"), false, r#"{"command":"status"}"#)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&router, Some(KEY), true, r#"{"command":"status"}"#)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &router,
            Some(KEY),
            false,
            r#"{"command":"install","force":true}"#
        )
        .await
        .0,
        StatusCode::BAD_REQUEST,
        "no field forces an install"
    );
    let refused: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'CONTROL_CHANNEL_REFUSED'",
    )
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(refused, 4);
}

/// `prro admin update auto on|off` through the channel: the service moves the switch in its
/// own database (`update::auto_install`, audited with the command line's entrance), `status`
/// names it, and the same position again changes nothing.
#[tokio::test]
async fn the_auto_install_switch_is_answered_by_the_service() {
    use prro::update::auto_install::{self, AutoInstall};
    let dir = tempfile::tempdir().unwrap();
    let (app, router) = stand(dir.path(), true).await;
    let r = report(
        &post(&router, Some(KEY), false, r#"{"command":"auto-off"}"#)
            .await
            .1,
    );
    assert_eq!(r.exit_code, 0, "{r:?}");
    assert!(
        r.stdout[0].starts_with("UPDATE_AUTO_INSTALL OK off (was on): "),
        "{r:?}"
    );
    assert_eq!(
        auto_install::mode(app.db()).await.unwrap(),
        AutoInstall::OnRequest
    );
    let r = report(
        &post(&router, Some(KEY), false, r#"{"command":"status"}"#)
            .await
            .1,
    );
    assert!(r.stdout.iter().any(|l| l == "auto_install=off"), "{r:?}");
    let r = report(
        &post(&router, Some(KEY), false, r#"{"command":"auto-off"}"#)
            .await
            .1,
    );
    assert_eq!(
        r.stdout,
        vec!["UPDATE_AUTO_INSTALL OK already off: nothing changed".to_string()]
    );
    let rows: Vec<(Option<String>, String)> =
        sqlx::query_as("SELECT actor, event_payload_json FROM audit_log WHERE event_type = ?")
            .bind(prro::update::events::AUTO_INSTALL_SET)
            .fetch_all(app.db())
            .await
            .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0.as_deref(), Some("cli"));
    // No field rides along with the switch.
    assert_eq!(
        post(
            &router,
            Some(KEY),
            false,
            r#"{"command":"auto-on","via":"manifest"}"#
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        auto_install::mode(app.db()).await.unwrap(),
        AutoInstall::OnRequest
    );
}

#[tokio::test]
async fn a_service_without_its_controller_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (_app, router) = stand(dir.path(), false).await;
    let r = report(
        &post(&router, Some(KEY), false, r#"{"command":"status"}"#)
            .await
            .1,
    );
    assert_eq!(r.exit_code, 69);
}
