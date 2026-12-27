//! The term of a go-offline at the two entrances of the PC — the command line (`--for`) and the
//! admin page's form: two hours unless said otherwise, said back, changed while it stands; a term
//! that cannot be read changes nothing. What the term does: `forced_offline.rs`.

mod admin_ui_common;
mod operator_actions_common;

use std::process::Command;

use admin_ui_common::{get, post, send, visible_text, Resp};
use axum::Router;
use operator_actions_common::*;
use prro::operator_actions::{run_command, ActionRequest};
use prro::services::offline_sync::offline_hold::{self, Hold};
use prro::services::time_budget::{EnforcementToggles, SystemClock};
use sqlx::SqlitePool;

async fn seed_codes(pool: &SqlitePool) {
    let codes: Vec<String> = (0..6).map(|i| format!("TERM-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
}

async fn hold(pool: &SqlitePool) -> Option<Hold> {
    offline_hold::shown(
        pool,
        &offline_hold::Deadlines::default(),
        &SystemClock,
        EnforcementToggles::default(),
        FN,
    )
    .await
    .unwrap()
}

/// Who holds the register, and for how long the term was.
async fn term(pool: &SqlitePool) -> (String, u32) {
    let hold = hold(pool).await.expect("held");
    (hold.by, hold.for_s)
}

async fn press(
    router: &Router,
    (cookie, csrf): &(String, String),
    fields: &[(&str, &str)],
) -> Resp {
    let mut form = vec![("reason", "drill"), ("csrf", csrf.as_str())];
    form.extend_from_slice(fields);
    let path = format!("/kasa/{FN}/obsluhovuvannia/go-offline");
    send(router, post(&path, Some(cookie), &form)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_asks_for_the_term_and_says_until_when() {
    let stand = stand(false).await;
    seed_codes(&stand.pool).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let signed = sign_in(&router).await;
    let page = || async {
        let path = format!("/kasa/{FN}/obsluhovuvannia");
        send(&router, get(&path, Some(&signed.0))).await.body
    };
    assert!(
        page().await.contains("<input name=\"for\" value=\"2h\""),
        "two hours offered"
    );

    // Not a term: said so, nothing changed.
    for bad in ["", "0", "2 дні"] {
        let r = press(&router, &signed, &[("for", bad), ("confirm", "1")]).await;
        assert_eq!(r.status.as_u16(), 400, "{bad:?}");
        assert!(r.body.contains("Вкажіть, на скільки перейти в офлайн"));
    }
    assert_eq!(mode(&stand.pool).await, "ONLINE");

    // The confirmation names the term and carries it on.
    let r = press(&router, &signed, &[("for", "30m")]).await;
    assert_eq!(mode(&stand.pool).await, "ONLINE", "asked first");
    let text = visible_text(&r.body);
    assert!(text.contains("Термін: 0 год 30 хв"), "{text}");
    assert!(
        r.body.contains("name=\"for\" value=\"1800s\""),
        "{}",
        r.body
    );
    let r = press(&router, &signed, &[("for", "1800s"), ("confirm", "1")]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert_eq!(mode(&stand.pool).await, "OFFLINE");
    assert_eq!(term(&stand.pool).await, ("admin_ui".to_string(), 1_800));

    let shown = visible_text(&page().await);
    let until = hold(&stand.pool).await.unwrap().until;
    let until = until
        .with_timezone(&chrono_tz::Europe::Kyiv)
        .format("%d.%m.%Y %H:%M");
    assert!(
        shown.contains(&format!("Офлайн за командою до {until}")),
        "{shown}"
    );

    // Changed while it stands: the same button, another term.
    let r = press(&router, &signed, &[("for", "3h"), ("confirm", "1")]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(r.body.contains("термін змінено"), "{}", r.body);
    assert_eq!(term(&stand.pool).await, ("admin_ui".to_string(), 10_800));
    service.stop().await;
}

/// The page says who ordered the offline, whichever entrance it came by.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_says_who_ordered_the_offline() {
    let stand = stand(false).await;
    seed_codes(&stand.pool).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let signed = sign_in(&router).await;
    let r = press(&router, &signed, &[("for", "2h"), ("confirm", "1")]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    for (by, words) in [
        ("admin_ui", "Команду дано: на цій сторінці."),
        ("collector", "Команду дано: розробник (збирач звітів)."),
        ("cli", "Команду дано: командою prro admin."),
    ] {
        if by != "admin_ui" {
            sqlx::query("UPDATE gateway_meta SET value = json_set(value, '$.by', ?) WHERE key = ?")
                .bind(by)
                .bind(offline_hold::key(FN))
                .execute(&stand.pool)
                .await
                .unwrap();
        }
        assert_eq!(term(&stand.pool).await, (by.to_string(), 7_200));
        let path = format!("/kasa/{FN}/obsluhovuvannia");
        let page = send(&router, get(&path, Some(&signed.0))).await.body;
        let shown = visible_text(&page);
        assert!(shown.contains(words), "{by}: {shown}");
    }
    service.stop().await;
}

/// A go-offline that asks for no term holds nothing, and says nothing of a hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_without_a_term_says_nothing_of_a_hold() {
    let stand = stand(true).await;
    seed_codes(&stand.pool).await;
    let service = Service::start(&stand, true).await;
    let ask = ActionRequest::GoOffline {
        fiscal_number: FN.into(),
        reason: "drill".into(),
        for_s: 0,
    };
    let report = run_command(&stand.config_path, ask, None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(report.stdout.len(), 1, "{report:?}");
    assert!(
        report.stdout[0].starts_with("ADMIN_GO_OFFLINE OK "),
        "{report:?}"
    );
    assert_eq!(mode(&stand.pool).await, "OFFLINE");
    assert_eq!(hold(&stand.pool).await, None);
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_holds_for_its_term() {
    let stand = stand(true).await;
    seed_codes(&stand.pool).await;
    let service = Service::start(&stand, true).await;
    let ask = |for_s| ActionRequest::GoOffline {
        fiscal_number: FN.into(),
        reason: "drill".into(),
        for_s,
    };
    let report = run_command(&stand.config_path, ask(5_400), None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report.stdout[1].starts_with("ADMIN_GO_OFFLINE HELD for_s=5400 "),
        "{report:?}"
    );
    assert_eq!(term(&stand.pool).await, ("cli".to_string(), 5_400));
    let report = run_command(&stand.config_path, ask(60), None).await;
    assert!(
        report.stdout[1].contains("the term is replaced"),
        "{report:?}"
    );
    assert_eq!(term(&stand.pool).await, ("cli".to_string(), 60));

    // A command line from before the term asks for none: the default.
    let old: ActionRequest = serde_json::from_value(serde_json::json!({
        "command": "go-offline", "fiscal_number": FN, "reason": "drill"
    }))
    .expect("an older request is read");
    assert_eq!(old, ask(offline_hold::DEFAULT_S));
    service.stop().await;
}

/// The binary's own `--for`: two hours when not given, checked before anything is opened.
#[test]
fn the_commands_option() {
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_prro"))
            .args(["admin", "go-offline"])
            .args(args)
            .output()
            .expect("the prro binary must start");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        )
    };
    let (_, help) = run(&["--help"]);
    assert!(help.contains("--for <TERM>"), "{help}");
    assert!(help.contains("[default: 2h]"), "{help}");
    let asked = ["--config", "none.toml", "--fn", FN, "--reason", "drill"];
    let (code, said) = run(&[&asked[..], &["--for", "0h"]].concat());
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("is not a term"), "{said}");
}
