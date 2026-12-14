//! Receipt printing, slice B1 — a register's print settings: migration 048 on a populated
//! database and its CHECKs, the repository's defaults, the admin settings form (round trip with
//! the CSRF token, a forged token, refused values that store nothing, the audit row), and the
//! one register profile every printed form uses (`print_view::register_print`) reading them.

mod admin_ui_common;
mod common;
mod console_stand;

use std::str::FromStr;

use admin_ui_common::{get, post, send};
use axum::http::StatusCode;
use console_stand::*;
use prro::db::repositories::print_settings::{self, StoredPrintSettings};
use prro::services::print_view::register_print;
use prro_print::Paper;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

const EVENT: &str = "ADMIN_FN_PRINT_SETTINGS_SET";

fn settings_page() -> String {
    format!("/kasa/{FN}/nalashtuvannia")
}

fn action() -> String {
    format!("/kasa/{FN}/nalashtuvannia/druk")
}

async fn stored_rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM print_settings")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(actor, payload)` of every print-settings audit row, oldest first.
async fn audit_rows(pool: &SqlitePool) -> Vec<(Option<String>, String)> {
    sqlx::query_as(
        "SELECT actor, event_payload_json FROM audit_log WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(EVENT)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn no_row_means_the_defaults_for_the_repository_the_profile_and_the_form() {
    let s = stand().await;
    let got = print_settings::get(s.db(), FN).await.unwrap();
    assert_eq!(got, StoredPrintSettings::default());
    assert_eq!(
        got.paper,
        Paper::Mm58,
        "operator decision D1: the narrow roll"
    );
    assert!(!got.console_auto_print && got.show_slip && got.footer_text.is_empty());
    assert_eq!(got.updated_at, None);

    let rp = register_print(s.db(), FN).await.unwrap();
    assert_eq!(rp.settings.paper, Paper::Mm58);
    assert_eq!(rp.settings.width().chars(), 29);
    assert!(rp.profile.show_slip);
    assert!(rp.profile.footer_lines.is_empty());

    let (cookie, _) = sign_in(&s.router).await;
    let page = send(&s.router, get(&settings_page(), Some(&cookie))).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(&format!("action=\"{}\"", action())));
    assert!(page.body.contains("name=\"paper\" value=\"57\" checked"));
    assert!(!page.body.contains("name=\"paper\" value=\"80\" checked"));
    assert!(page.body.contains("name=\"show_slip\" value=\"1\" checked"));
    assert!(!page
        .body
        .contains("name=\"console_auto_print\" value=\"1\" checked"));
}

#[tokio::test]
async fn the_form_round_trips_with_its_audit_row_and_reaches_the_printed_profile() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;

    let r = send(
        &s.router,
        post(
            &action(),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("paper", "80"),
                ("console_auto_print", "1"),
                ("footer", "Дякуємо!  \r\n<b>Знову</b>\r\n\r\n"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        r.body.contains("Налаштування друку збережено"),
        "{}",
        r.body
    );

    let got = print_settings::get(s.db(), FN).await.unwrap();
    assert_eq!(got.paper, Paper::Mm80);
    assert!(got.console_auto_print);
    assert!(!got.show_slip, "an unticked box is off");
    assert_eq!(got.footer_text, "Дякуємо!\n<b>Знову</b>");
    assert!(got.updated_at.is_some());

    // The page shows what is stored, the footer escaped.
    assert!(r.body.contains("name=\"paper\" value=\"80\" checked"));
    assert!(r
        .body
        .contains("name=\"console_auto_print\" value=\"1\" checked"));
    assert!(!r.body.contains("name=\"show_slip\" value=\"1\" checked"));
    assert!(r.body.contains("&lt;b&gt;Знову&lt;/b&gt;"));
    assert!(!r.body.contains("<b>Знову"));

    // The one profile of every printed form reads them.
    let rp = register_print(s.db(), FN).await.unwrap();
    assert_eq!(rp.settings.paper, Paper::Mm80);
    assert_eq!(rp.settings.width().chars(), 40);
    assert!(!rp.profile.show_slip);
    assert_eq!(rp.profile.footer_lines, vec!["Дякуємо!", "<b>Знову</b>"]);

    // One audit row, by the admin page, with the new values and no previous ones.
    let audit = audit_rows(s.db()).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0.as_deref(), Some("admin_ui"));
    let payload: serde_json::Value = serde_json::from_str(&audit[0].1).unwrap();
    assert_eq!(payload["new"]["paper_width_mm"], 80);
    assert_eq!(payload["new"]["console_auto_print"], true);
    assert!(payload["previous"].is_null());

    // A second change; the audit row keeps what was there before.
    let r = send(
        &s.router,
        post(
            &action(),
            Some(&cookie),
            &[("csrf", &csrf), ("paper", "57"), ("show_slip", "1")],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let got = print_settings::get(s.db(), FN).await.unwrap();
    assert_eq!(
        (
            got.paper,
            got.console_auto_print,
            got.show_slip,
            got.footer_text.as_str()
        ),
        (Paper::Mm58, false, true, "")
    );
    assert_eq!(stored_rows(s.db()).await, 1, "one row per register");
    let audit = audit_rows(s.db()).await;
    assert_eq!(audit.len(), 2);
    let payload: serde_json::Value = serde_json::from_str(&audit[1].1).unwrap();
    assert_eq!(payload["previous"]["paper_width_mm"], 80);
    assert_eq!(payload["new"]["paper_width_mm"], 57);
}

#[tokio::test]
async fn a_forged_token_a_signed_out_post_or_a_bad_value_stores_nothing() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;

    let forged = send(
        &s.router,
        post(
            &action(),
            Some(&cookie),
            &[("csrf", "forged"), ("paper", "80")],
        ),
    )
    .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN, "{}", forged.body);

    let signed_out = send(
        &s.router,
        post(&action(), None, &[("csrf", &csrf), ("paper", "80")]),
    )
    .await;
    assert_eq!(signed_out.status, StatusCode::SEE_OTHER);
    assert_eq!(signed_out.location(), Some("/login"));

    let long_line = "ї".repeat(print_settings::FOOTER_MAX_LINE_CHARS + 1);
    let six_lines = "1\n2\n3\n4\n5\n6";
    let bad: Vec<Vec<(&str, &str)>> = vec![
        vec![("paper", "58")],
        vec![("paper", "")],
        vec![],
        vec![("paper", "80 ")],
        vec![("paper", "800")],
        vec![("paper", "80"), ("footer", long_line.as_str())],
        vec![("paper", "80"), ("footer", six_lines)],
        vec![("paper", "80"), ("footer", "a\tb")],
    ];
    for fields in bad {
        let mut form = vec![("csrf", csrf.as_str())];
        form.extend(fields.iter().copied());
        let r = send(&s.router, post(&action(), Some(&cookie), &form)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{fields:?}: {}", r.body);
        assert!(r.body.contains("banner bad"), "{fields:?}");
    }

    // An unknown register: refused too.
    let unknown = send(
        &s.router,
        post(
            "/kasa/4999999999/nalashtuvannia/druk",
            Some(&cookie),
            &[("csrf", &csrf), ("paper", "80")],
        ),
    )
    .await;
    assert_ne!(unknown.status, StatusCode::OK, "{}", unknown.body);

    assert_eq!(stored_rows(s.db()).await, 0, "nothing stored");
    assert!(audit_rows(s.db()).await.is_empty(), "nothing audited");
    assert_eq!(
        print_settings::get(s.db(), FN).await.unwrap(),
        StoredPrintSettings::default()
    );
}

/// A refused footer says on the page what is wrong with it, naming the line.
#[tokio::test]
async fn a_refused_footer_says_why_on_the_page() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;

    let long_second = format!("Дякуємо\n{}", "ї".repeat(65));
    for (footer, says) in [
        ("1\n2\n3\n4\n5\n6", "Текст унизу чека — не більше 5 рядків."),
        (
            long_second.as_str(),
            "Рядок 2 тексту внизу чека довший за 64 символів.",
        ),
        (
            "a\nb\nc\td",
            "Рядок 3 тексту внизу чека містить службовий символ (табуляцію тощо).",
        ),
    ] {
        let r = send(
            &s.router,
            post(
                &action(),
                Some(&cookie),
                &[("csrf", &csrf), ("paper", "80"), ("footer", footer)],
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{footer:?}: {}", r.body);
        assert!(r.body.contains(says), "{footer:?}: {says:?} in {}", r.body);
    }
    assert_eq!(stored_rows(s.db()).await, 0, "nothing stored");
}

// ── migration 048 ───────────────────────────────────────────────────────────

async fn table_exists(pool: &SqlitePool, table: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
    )
    .bind(table)
    .fetch_one(pool)
    .await
    .unwrap()
        == 1
}

async fn insert_row(
    pool: &SqlitePool,
    fiscal_number: &str,
    mm: i64,
    auto: i64,
    slip: i64,
    footer: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO print_settings (fiscal_number, paper_width_mm, console_auto_print, \
         show_slip, footer_text, updated_at) VALUES (?, ?, ?, ?, ?, '2026-12-13T00:00:00+00:00')",
    )
    .bind(fiscal_number)
    .bind(mm)
    .bind(auto)
    .bind(slip)
    .bind(footer)
    .execute(pool)
    .await
    .map(|_| ())
}

/// A database migrated up to 047 that already holds a register and its scheduled Z, opened by the
/// gateway (`db::open_pool`, which applies 048): the new table is there, empty, nothing else is
/// touched, the register reads the defaults; the CHECKs refuse every out-of-range value.
#[tokio::test]
async fn migration_048_applies_on_a_populated_database_and_its_checks_refuse_out_of_range() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let opts = SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))
        .unwrap()
        .create_if_missing(true)
        .foreign_keys(true);
    let old = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    let mut up_to_047 = sqlx::migrate::Migrator::new(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/migrations"
    )))
    .await
    .unwrap();
    up_to_047.migrations = std::borrow::Cow::Owned(
        up_to_047
            .migrations
            .iter()
            .filter(|m| m.version < 48)
            .cloned()
            .collect(),
    );
    up_to_047.run(&old).await.unwrap();
    assert!(!table_exists(&old, "print_settings").await);
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&old)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scheduled_z (fiscal_number, at_minute, enabled, updated_at) \
         VALUES (?, 1320, 1, '2026-12-01T00:00:00+00:00')",
    )
    .bind(FN)
    .execute(&old)
    .await
    .unwrap();
    old.close().await;

    let pool = prro::db::open_pool(&path).await.unwrap();
    assert!(table_exists(&pool, "print_settings").await);
    assert_eq!(stored_rows(&pool).await, 0);
    let registers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_number_config")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(registers, 1);
    let schedule: (i64, i64) =
        sqlx::query_as("SELECT at_minute, enabled FROM scheduled_z WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(schedule, (1320, 1), "an existing table is untouched");
    assert_eq!(
        print_settings::get(&pool, FN).await.unwrap(),
        StoredPrintSettings::default()
    );

    // The CHECKs.
    let longest = "x".repeat(330);
    insert_row(&pool, FN, 80, 1, 0, &longest)
        .await
        .expect("a valid row");
    sqlx::query("DELETE FROM print_settings")
        .execute(&pool)
        .await
        .unwrap();
    let too_long = "x".repeat(331);
    for (what, fiscal, mm, auto, slip, footer) in [
        ("paper 58", FN, 58, 0, 1, ""),
        ("paper 0", FN, 0, 0, 1, ""),
        ("auto 2", FN, 80, 2, 1, ""),
        ("slip -1", FN, 80, 0, -1, ""),
        ("footer 331", FN, 80, 0, 1, too_long.as_str()),
        ("unknown register", "4999999999", 80, 0, 1, ""),
    ] {
        assert!(
            insert_row(&pool, fiscal, mm, auto, slip, footer)
                .await
                .is_err(),
            "{what} is refused"
        );
    }
    assert_eq!(stored_rows(&pool).await, 0);
}
