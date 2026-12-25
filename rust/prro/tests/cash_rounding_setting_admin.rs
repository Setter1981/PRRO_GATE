//! Migration 059 — the setting "how the cash console rounds a cash receipt" at its two entries, over
//! the console stand: the register's settings page and `prro admin set-cash-rounding` write the
//! same row and the same audit row `ADMIN_FN_CASH_ROUNDING_SET`. What each choice does to a receipt
//! is in `admin_ui_console_rounding.rs`.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text};
use console_stand::*;
use prro::admin_w4_z0::{run_set_cash_rounding, set_cash_rounding_by, CfgAdminError};
use prro::db::repositories::cash_rounding_settings::{self, CashRoundingMode};
use serde_json::{json, Value};
use sqlx::SqlitePool;

/// The rows of the setting: `(register, mode)`.
async fn stored(db: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT fiscal_number, mode FROM cash_rounding_settings")
        .fetch_all(db)
        .await
        .unwrap()
}

/// The audit rows of the setting: `(actor, severity, register, payload)`.
async fn audited(db: &SqlitePool) -> Vec<(Option<String>, String, String, Value)> {
    let rows: Vec<(Option<String>, String, String, String)> = sqlx::query_as(
        "SELECT actor, severity, entity_id, event_payload_json FROM audit_log \
         WHERE event_type = 'ADMIN_FN_CASH_ROUNDING_SET' ORDER BY audit_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(actor, severity, id, p)| (actor, severity, id, serde_json::from_str(&p).unwrap()))
        .collect()
}

/// What the audit row says of a change.
fn change(mode: &str, previous: &str, previous_set: bool) -> Value {
    json!({"fn": FN, "mode": mode, "previous": previous, "previous_set": previous_set})
}

/// The page: the three choices, the default checked, each change with its message, its row and its
/// audit row; a form without a choice is refused with nothing written.
#[tokio::test]
async fn the_settings_page_shows_and_changes_the_rounding_and_audits_it() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(
        &s.router,
        get(&format!("/kasa/{FN}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200);
    // The section alone: the page holds other settings with a choice of their own.
    let section = |body: &str| {
        let at = body.find("id=\"zaokruhlennia\"").expect("the section");
        body[at..at + body[at..].find("</section>").unwrap()].to_string()
    };
    let first = section(&page.body);
    assert!(
        first.contains(
            "<h2>Заокруглення готівки в касі-консолі</h2><span class=\"now\">до 10 копійок</span>"
        ),
        "{first}"
    );
    assert!(first.contains("prro admin set-cash-rounding"), "{first}");
    assert_eq!(first.matches("type=\"radio\"").count(), 3);

    let action = format!("/kasa/{FN}/nalashtuvannia/zaokruhlennia");
    let checked = |body: &str, mode: &str| {
        let s = section(body);
        assert!(s.contains(&format!("value=\"{mode}\" checked>")), "{s}");
        assert_eq!(s.matches(" checked>").count(), 1, "{s}");
    };
    checked(&page.body, "ten");

    // No choice, and one that is none of the three: refused, nothing written.
    for form in [
        vec![("csrf", csrf.as_str())],
        vec![("csrf", csrf.as_str()), ("mode", "table")],
    ] {
        let r = send(&s.router, post(&action, Some(&cookie), &form)).await;
        assert_eq!(r.status.as_u16(), 400);
        assert!(visible_text(&r.body).contains("Оберіть, як заокруглювати готівку"));
    }
    assert_eq!(stored(s.db()).await, vec![]);

    for (mode, row, message) in [
        (
            "fifty",
            "FIFTY",
            "Каса-консоль заокруглюватиме готівку до 50 копійок. Діє з наступного чека.",
        ),
        (
            "none",
            "NONE",
            "Каса-консоль не заокруглюватиме готівку. Діє з наступного чека.",
        ),
        (
            "ten",
            "TEN",
            "Каса-консоль заокруглюватиме готівку до 10 копійок. Діє з наступного чека.",
        ),
    ] {
        let form = [("csrf", csrf.as_str()), ("mode", mode)];
        let r = send(&s.router, post(&action, Some(&cookie), &form)).await;
        assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
        assert!(visible_text(&r.body).contains(message), "{mode}");
        checked(&r.body, mode);
        assert_eq!(
            stored(s.db()).await,
            vec![(FN.to_string(), row.to_string())]
        );
    }
    let by_page = |payload| {
        (
            Some("admin_ui".to_string()),
            "INFO".to_string(),
            FN.to_string(),
            payload,
        )
    };
    assert_eq!(
        audited(s.db()).await,
        vec![
            by_page(change("fifty", "ten", false)),
            by_page(change("none", "fifty", true)),
            by_page(change("ten", "none", true)),
        ]
    );
    // The register's journal names the event in words.
    assert_eq!(
        prro::admin_ui::glossary::audit_event("ADMIN_FN_CASH_ROUNDING_SET"),
        Some("змінено заокруглення готівки в касі-консолі")
    );
}

/// An empty or unknown register writes nothing.
#[tokio::test]
async fn the_setting_refuses_an_unknown_register() {
    let s = stand_with(false).await;
    assert!(matches!(
        set_cash_rounding_by(s.db(), "  ", CashRoundingMode::Fifty, None).await,
        Err(CfgAdminError::EmptyArgument("fn"))
    ));
    assert!(matches!(
        set_cash_rounding_by(s.db(), "4999999999", CashRoundingMode::Fifty, None).await,
        Err(CfgAdminError::FiscalNumberNotInConfig(_))
    ));
    assert_eq!(stored(s.db()).await, vec![]);
    assert_eq!(audited(s.db()).await, vec![]);
}

/// `prro admin set-cash-rounding --config … --fn … --mode ten|fifty|none`: through the config file;
/// a bad mode is a usage error (exit 64) before anything is opened.
#[tokio::test]
async fn the_command_line_sets_the_rounding_through_the_config_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("prro.toml");
    let text = config_toml(dir.path());
    std::fs::write(&cfg_path, &text).expect("write config");
    // Migrate both databases and add the register, then stop.
    let app = prro::app::App::boot(prro::config::AppConfig::from_toml(&text).expect("config"))
        .await
        .expect("boot");
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .expect("register");
    drop(app);

    let bad = run_set_cash_rounding(&cfg_path, FN.to_string(), "table")
        .await
        .expect_err("a bad mode");
    assert!(
        matches!(&bad, CfgAdminError::InvalidCashRoundingMode(m) if m == "table"),
        "{bad:?}"
    );
    assert_eq!(bad.exit_code(), 64);

    for mode in ["fifty", "none"] {
        run_set_cash_rounding(&cfg_path, FN.to_string(), mode)
            .await
            .expect("set");
    }
    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .expect("reopen");
    assert_eq!(
        stored(&pool).await,
        vec![(FN.to_string(), "NONE".to_string())]
    );
    assert_eq!(
        cash_rounding_settings::get(&pool, FN).await.unwrap(),
        CashRoundingMode::None
    );
    let by_command = |payload| (None, "INFO".to_string(), FN.to_string(), payload);
    assert_eq!(
        audited(&pool).await,
        vec![
            by_command(change("fifty", "ten", false)),
            by_command(change("none", "fifty", true)),
        ]
    );
    pool.close().await;
}
