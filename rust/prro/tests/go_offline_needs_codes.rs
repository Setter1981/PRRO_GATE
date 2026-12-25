//! The operator's go-offline needs an offline code (rehearsal 2026-12-15).
//!
//! An offline session's first document, its BEGIN, takes an offline code. With an empty pool the
//! operator's `go-offline` used to put the register OFFLINE anyway, with an OPEN session in which
//! every sale and the Z were refused (`503 OFFLINE_SESSION_BEGIN_PENDING`, "node refused
//! fiscalization") while the session counted against the offline time limits. Now both
//! entrances — the command line (here through the running service's control channel) and the
//! admin page — refuse it before anything is written, by the count the automatic entry asks
//! (`auto_entry::unused_offline_codes`), and say to request codes first. With a code the
//! register goes offline as before. The library door `admin::go_offline` is unchanged.

mod admin_ui_common;
mod operator_actions_common;

use admin_ui_common::{get, post, send, Resp};
use axum::Router;
use operator_actions_common::*;
use prro::operator_actions::{run_command, ActionRequest};
use sqlx::SqlitePool;

fn go_offline() -> ActionRequest {
    ActionRequest::GoOffline {
        fiscal_number: FN.into(),
        reason: "drill".into(),
        for_s: 7_200,
    }
}

/// One offline code as the tax service issues them.
async fn seed_one_code(pool: &SqlitePool) {
    prro::admin::seed_dps_offline_codes(pool, FN, &["GO-OFF-CODE-1".to_string()])
        .await
        .expect("seed a code");
}

async fn sessions(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Mode, offline sessions, and the state-change audit rows of a go-offline.
async fn state(pool: &SqlitePool) -> (String, i64, usize, usize) {
    (
        mode(pool).await,
        sessions(pool).await,
        rows(pool, "ADMIN_GO_OFFLINE").await.len(),
        rows(pool, "OFFLINE_SESSION_OPENED").await.len(),
    )
}

/// The command line, the service running: refused with exit 64 and a message that says to
/// request codes first; nothing changed. With one code: offline, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_refuses_go_offline_with_no_offline_code() {
    let stand = stand(true).await;
    let service = Service::start(&stand, true).await;

    let report = run_command(&stand.config_path, go_offline(), None).await;
    assert_eq!(report.exit_code, 64, "{report:?}");
    let said = report.stderr.join("\n");
    for words in [
        "prro admin go-offline: ",
        "NO_OFFLINE_CODES",
        "prro admin request-offline-codes",
        "Запросити коди…",
        "nothing was changed",
    ] {
        assert!(said.contains(words), "{words}: {said}");
    }
    assert_eq!(
        state(&stand.pool).await,
        ("ONLINE".to_string(), 0, 0, 0),
        "nothing was written"
    );

    // Ordinal-only codes (`prro admin seed-codes`, no `dps_code`) are not codes the session's
    // BEGIN can take: still refused.
    prro::admin::seed_offline_codes(&stand.pool, FN, 1, 3, "drill")
        .await
        .expect("seed-codes");
    let report = run_command(&stand.config_path, go_offline(), None).await;
    assert_eq!(report.exit_code, 64, "{report:?}");
    assert_eq!(state(&stand.pool).await, ("ONLINE".to_string(), 0, 0, 0));

    seed_one_code(&stand.pool).await;
    let report = run_command(&stand.config_path, go_offline(), None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report.stdout[0].starts_with(&format!("ADMIN_GO_OFFLINE OK fiscal_number={FN}")),
        "{report:?}"
    );
    assert_eq!(state(&stand.pool).await, ("OFFLINE".to_string(), 1, 1, 1));
    service.stop().await;
}

async fn press_go_offline(router: &Router, cookie: &str, csrf: &str) -> Resp {
    send(
        router,
        post(
            &format!("/kasa/{FN}/obsluhovuvannia/go-offline"),
            Some(cookie),
            &[("reason", "drill"), ("csrf", csrf), ("confirm", "1")],
        ),
    )
    .await
}

/// The admin page: the button stays (the refusal explains itself); pressed with no code, the
/// page says in words to request codes first, under it the command line's own sentence; nothing
/// changed. With one code: offline, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_admin_page_refuses_go_offline_with_no_offline_code() {
    let stand = stand(false).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;

    let page = send(
        &router,
        get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie)),
    )
    .await;
    assert!(
        page.body
            .contains(&format!("action=\"/kasa/{FN}/obsluhovuvannia/go-offline\"")),
        "{}",
        page.body
    );

    let r = press_go_offline(&router, &cookie, &csrf).await;
    assert_eq!(r.status.as_u16(), 409, "{}", r.body);
    for words in [
        "У каси немає офлайн-кодів, а без коду офлайн-сесія не почнеться. Спершу запросіть коди \
         («Запросити коди…»), тоді переходьте в офлайн. Нічого не змінено.",
        "NO_OFFLINE_CODES",
    ] {
        assert!(r.body.contains(words), "{words}: {}", r.body);
    }
    assert_eq!(
        state(&stand.pool).await,
        ("ONLINE".to_string(), 0, 0, 0),
        "nothing was written"
    );

    seed_one_code(&stand.pool).await;
    let r = press_go_offline(&router, &cookie, &csrf).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert_eq!(state(&stand.pool).await, ("OFFLINE".to_string(), 1, 1, 1));
    service.stop().await;
}

/// The library door the automatic entry's machinery and the older tests call is unchanged: it
/// still takes a register with no code offline (the operator's entrances ask first).
#[tokio::test]
async fn the_library_door_is_unchanged() {
    let stand = stand(false).await;
    prro::admin::go_offline(&stand.pool, FN, "drill")
        .await
        .expect("the library door does not ask for codes");
    assert_eq!(state(&stand.pool).await, ("OFFLINE".to_string(), 1, 1, 1));
}

/// The go-offline the command line asks for, with `reason`; its report.
async fn command_line(stand: &Stand, reason: &str) -> prro::operator_actions::ActionReport {
    run_command(
        &stand.config_path,
        ActionRequest::GoOffline {
            fiscal_number: FN.into(),
            reason: reason.into(),
            for_s: 7_200,
        },
        None,
    )
    .await
}

/// The refusals that came before the code check keep their place with an empty pool: an empty
/// reason is refused for the reason, not for the codes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_code_an_empty_reason_is_still_refused_for_the_reason() {
    let stand = stand(true).await;
    let service = Service::start(&stand, true).await;

    let report = command_line(&stand, "  ").await;
    assert_eq!(report.exit_code, 64, "{report:?}");
    let said = report.stderr.join("\n");
    assert!(
        said.contains("--reason MUST be a non-empty, non-whitespace description"),
        "the reason refusal: {said}"
    );
    assert!(!said.contains("NO_OFFLINE_CODES"), "{said}");
    assert_eq!(state(&stand.pool).await, ("ONLINE".to_string(), 0, 0, 0));
    service.stop().await;
}

/// The same for a register that is not ONLINE (already OFFLINE, or in STOP): refused for its
/// mode, not for the codes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_code_a_register_not_online_is_still_refused_for_its_mode() {
    let stand = stand(true).await;
    let service = Service::start(&stand, true).await;

    for mode_now in ["OFFLINE", "STOP_MODE"] {
        set_mode(&stand.pool, mode_now).await;
        let report = command_line(&stand, "drill").await;
        assert_eq!(report.exit_code, 64, "{mode_now}: {report:?}");
        let said = report.stderr.join("\n");
        assert!(
            said.contains(&format!("current mode is \"{mode_now}\", expected ONLINE")),
            "{mode_now}: the mode refusal: {said}"
        );
        assert!(!said.contains("NO_OFFLINE_CODES"), "{mode_now}: {said}");
        assert_eq!(
            (mode(&stand.pool).await, sessions(&stand.pool).await),
            (mode_now.to_string(), 0),
            "{mode_now}: nothing changed"
        );
    }
    service.stop().await;
}
