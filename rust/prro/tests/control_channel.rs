//! Slice D — the service's control channel (`runtime::control`): how `prro admin <ledger
//! command>` works while the service runs.
//!
//! - the command line, while a service serves the database, goes through the channel — never
//!   writes the database itself (it could not even take the singleton lock) — and prints the
//!   service's answer;
//! - the service running but its channel unreachable (off, no key file, a stale key) → an error,
//!   nothing changed, NEVER a fallback to writing the database itself;
//! - a wrong or missing key, a browser's `Origin`, a malformed or oversize body, an unknown path
//!   → refused and audited (never the key that was sent), nothing changed;
//! - a non-loopback address is refused; the key file is the owner's only, holds a new key at
//!   every start, and is removed on a clean stop.

mod admin_ui_common;
mod operator_actions_common;

use operator_actions_common::*;
use prro::config::ControlCfg;
use prro::operator_actions::{run_command, ActionReport, ActionRequest};
use prro::runtime::control::{self, ControlBindError, KEY_HEADER};
use prro::runtime::singleton::{self, Holder};

fn reset() -> ActionRequest {
    ActionRequest::ResetStopMode {
        fiscal_number: FN.into(),
        reason: "network restored".into(),
    }
}

/// POST `body` to the channel with `headers`: (status, body).
async fn raw_post(
    addr: std::net::SocketAddr,
    path: &str,
    headers: Vec<(&'static str, String)>,
    body: String,
) -> (u16, String) {
    let url = format!("http://{addr}{path}");
    tokio::task::spawn_blocking(move || {
        let mut req = ureq::post(&url).set("Content-Type", "application/json");
        for (k, v) in &headers {
            req = req.set(k, v);
        }
        match req.send_string(&body) {
            Ok(r) => (r.status(), r.into_string().unwrap()),
            Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
            Err(e) => panic!("transport: {e}"),
        }
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_goes_through_the_running_service() {
    let stand = stand(true).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, true).await;
    assert_eq!(
        singleton::who_holds(&stand.cfg.database.db_path).unwrap(),
        Holder::Service
    );
    // The command could not write the database itself: the service holds it.
    assert!(singleton::acquire(&stand.cfg.database.db_path).is_err());

    let report = run_command(&stand.config_path, reset(), None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(mode(&stand.pool).await, "ONLINE");
    let calls = rows(&stand.pool, "OPERATOR_ACTION").await;
    assert_eq!(calls.len(), 1, "run by the service: {calls:?}");
    assert!(
        calls[0].2.contains("\"via\":\"control_channel\""),
        "{calls:?}"
    );

    // `--host` belongs to the stopped command only.
    let codes = ActionRequest::RequestOfflineCodes {
        fiscal_number: FN.into(),
        size: None,
        di: 1,
    };
    let refused = run_command(&stand.config_path, codes, Some("https://example.invalid")).await;
    assert_eq!(refused.exit_code, 64, "{refused:?}");
    assert!(refused.stderr[0].contains("--host is not used while the service runs"));
    service.stop().await;
}

fn assert_unreachable(report: &ActionReport) {
    assert_eq!(report.exit_code, 69, "{report:?}");
    assert!(
        report.stderr[0].contains("control channel could not be reached")
            && report.stderr[0].contains("Nothing was changed"),
        "{report:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_service_without_a_reachable_channel_is_an_error_not_a_local_write() {
    let stand = stand(false).await;
    set_mode(&stand.pool, "STOP_MODE").await;

    // Running, channel off: no key file.
    let service = Service::start(&stand, false).await;
    let report = run_command(&stand.config_path, reset(), None).await;
    assert_unreachable(&report);
    assert!(report.stderr[0].contains("no key file"), "{report:?}");
    assert_eq!(mode(&stand.pool).await, "STOP_MODE");
    assert!(rows(&stand.pool, "ADMIN_STOP_MODE_RESET").await.is_empty());

    // A key file left by an earlier run (a dead port, an old key).
    std::fs::write(
        control::key_file_path(&stand.cfg.database.db_path),
        r#"{"listen":"127.0.0.1:9","key":"00","pid":1}"#,
    )
    .unwrap();
    let report = run_command(&stand.config_path, reset(), None).await;
    assert_unreachable(&report);
    assert_eq!(mode(&stand.pool).await, "STOP_MODE");
    service.stop().await;

    // A running channel, a stale key: refused by the service, still no local write.
    let stand = stand_with_channel_and_stale_key().await;
    let report = run_command(&stand.0.config_path, reset(), None).await;
    assert_unreachable(&report);
    assert!(report.stderr[0].contains("HTTP 401"), "{report:?}");
    assert_eq!(mode(&stand.0.pool).await, "STOP_MODE");
    assert!(rows(&stand.0.pool, "ADMIN_STOP_MODE_RESET")
        .await
        .is_empty());
    stand.1.stop().await;
}

async fn stand_with_channel_and_stale_key() -> (Stand, Service) {
    let stand = stand(true).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, true).await;
    let ch = service.channel.as_ref().unwrap();
    std::fs::write(
        &ch.key_path,
        format!(
            r#"{{"listen":"{}","key":"{}","pid":1}}"#,
            ch.addr,
            "ab".repeat(32)
        ),
    )
    .unwrap();
    (stand, service)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_runs_by_itself_when_nothing_holds_the_database() {
    let stand = stand(true).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    assert_eq!(
        singleton::who_holds(&stand.cfg.database.db_path).unwrap(),
        Holder::Nobody
    );
    let report = run_command(&stand.config_path, reset(), None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(mode(&stand.pool).await, "ONLINE");
    assert!(rows(&stand.pool, "OPERATOR_ACTION").await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_are_audited_and_change_nothing() {
    let stand = stand(true).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, true).await;
    let ch = service.channel.as_ref().unwrap();
    let good = serde_json::to_string(&reset()).unwrap();
    let wrong_key = "cd".repeat(32);

    #[allow(clippy::type_complexity)]
    let cases: Vec<(&str, Vec<(&'static str, String)>, String, u16)> = vec![
        ("/v1/action", vec![], good.clone(), 401),
        (
            "/v1/action",
            vec![(KEY_HEADER, wrong_key.clone())],
            good.clone(),
            401,
        ),
        (
            "/v1/action",
            vec![
                (KEY_HEADER, ch.key.clone()),
                ("Origin", "http://127.0.0.1:8443".into()),
            ],
            good.clone(),
            403,
        ),
        (
            "/v1/action",
            vec![(KEY_HEADER, ch.key.clone())],
            "{\"command\":\"restore-backup\"}".into(),
            400,
        ),
        (
            "/v1/action",
            vec![(KEY_HEADER, ch.key.clone())],
            format!("{{\"pad\":\"{}\"}}", "x".repeat(control::MAX_BODY_BYTES)),
            413,
        ),
        (
            "/v1/other",
            vec![(KEY_HEADER, ch.key.clone())],
            good.clone(),
            404,
        ),
    ];
    let n = cases.len();
    for (path, headers, body, want) in cases {
        let (status, text) = raw_post(ch.addr, path, headers, body).await;
        assert_eq!(status, want, "{path}: {text}");
        assert_eq!(
            mode(&stand.pool).await,
            "STOP_MODE",
            "{path} {want}: nothing changed"
        );
    }
    let refused = rows(&stand.pool, control::REFUSED_EVENT).await;
    assert_eq!(refused.len(), n, "every refusal audited: {refused:?}");
    for (_, _, payload) in &refused {
        assert!(
            !payload.contains(&wrong_key),
            "the key sent is never recorded"
        );
        assert!(!payload.contains(&ch.key), "the key is never recorded");
    }
    assert!(rows(&stand.pool, "OPERATOR_ACTION").await.is_empty());

    // The right key: done.
    let (status, text) = raw_post(
        ch.addr,
        "/v1/action",
        vec![(KEY_HEADER, ch.key.clone())],
        good,
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let report: ActionReport = serde_json::from_str(&text).unwrap();
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(mode(&stand.pool).await, "ONLINE");
    service.stop().await;
}

/// Any program of this computer can call the channel without the key, thousands of times: every
/// call is refused, and the ledger gets one row per reason in a minute.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_of_refused_calls_leaves_one_row_per_reason() {
    let stand = stand(true).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, true).await;
    let ch = service.channel.as_ref().unwrap();
    let good = serde_json::to_string(&reset()).unwrap();
    for _ in 0..30 {
        let (status, _) = raw_post(ch.addr, "/v1/action", vec![], good.clone()).await;
        assert_eq!(status, 401);
        let (status, _) = raw_post(
            ch.addr,
            "/v1/other",
            vec![(KEY_HEADER, ch.key.clone())],
            good.clone(),
        )
        .await;
        assert_eq!(status, 404);
    }
    let refused = rows(&stand.pool, control::REFUSED_EVENT).await;
    assert_eq!(refused.len(), 2, "one row per reason: {refused:?}");
    for (_, _, payload) in &refused {
        let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(payload["suppressed"], 0, "nothing was left out before it");
    }
    assert_eq!(mode(&stand.pool).await, "STOP_MODE");
    service.stop().await;
}

#[tokio::test]
async fn only_a_loopback_address_is_bound() {
    for (listen, loopback) in [
        ("0.0.0.0:0", false),
        ("192.168.1.10:0", false),
        ("[::]:0", false),
        ("127.0.0.1:0", true),
        ("[::1]:0", true),
    ] {
        let r = control::bind_if_enabled(&ControlCfg {
            enabled: true,
            listen: listen.into(),
        })
        .await;
        match (loopback, r) {
            (false, Err(ControlBindError::NonLoopback(_))) => {}
            (true, Ok(Some(_))) => {}
            // An IPv6 loopback may be unavailable on a test machine.
            (true, Err(ControlBindError::Bind { .. })) if listen.starts_with('[') => {}
            (_, other) => panic!("{listen}: {other:?}"),
        }
    }
    assert!(matches!(
        control::bind_if_enabled(&ControlCfg {
            enabled: true,
            listen: "localhost:1".into()
        })
        .await,
        Err(ControlBindError::Unparseable(_))
    ));
    assert!(control::bind_if_enabled(&ControlCfg {
        enabled: false,
        listen: "0.0.0.0:0".into()
    })
    .await
    .unwrap()
    .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_file_is_private_new_at_every_start_and_removed_on_stop() {
    let stand = stand(true).await;
    let service = Service::start(&stand, true).await;
    let (path, first_key, addr) = {
        let ch = service.channel.as_ref().unwrap();
        (ch.key_path.clone(), ch.key.clone(), ch.addr)
    };
    assert_eq!(path, control::key_file_path(&stand.cfg.database.db_path));
    let file: control::KeyFile =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(file.key, first_key);
    assert_eq!(file.listen, addr.to_string());
    assert_eq!(first_key.len(), 64);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "owner only");
    }
    service.stop().await;
    assert!(!path.exists(), "removed on a clean stop");

    let again = Service::start(&stand, true).await;
    let second_key = again.channel.as_ref().unwrap().key.clone();
    assert_ne!(second_key, first_key, "a new key at every start");
    again.stop().await;
}
