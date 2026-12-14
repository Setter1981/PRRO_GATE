//! Migration 052 — the operator's setting "cash in the drawer across shifts" (operator decision
//! 2026-12-14) at its two entries and at the register's REST listener, over the console stand
//! (the one production write path, real migrated databases, a stub tax service that accepts
//! everything — nothing contacts a real server):
//!
//! - the register's settings page shows the mode in force (no row: «обнуляти») and changes it, the
//!   change audited `ADMIN_FN_CASH_CARRY_SET` with the previous mode;
//! - `prro admin set-cash-carry` (its library entry, through a config file) does the same, and a
//!   bad `--mode` is a usage error;
//! - on a RESET register (the default) the X report's drawer and the pre-inbox cash-out guard
//!   (`CASH_INSUFFICIENT`) count only the shift's own cash, and the Z prints «ГОТІВКА У СЕЙФІ» as
//!   that cash — yesterday's is not added.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::admin_w4_z0::{run_set_cash_carry, set_cash_carry_by, CfgAdminError};
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::db::repositories::cash_carry_settings::{self, CashCarryMode};
use prro::runtime::ingress::server::{router, IngressState};
use serde_json::{json, Value};
use tower::ServiceExt;

const EVENT: &str = "ADMIN_FN_CASH_CARRY_SET";

// ── the register's REST listener ────────────────────────────────────────────

fn ingress(s: &Stand) -> Router {
    router(IngressState {
        main_pool: s.app.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: s.write_path.clone(),
        key_valid_to: None,
        registry: None,
    })
}

async fn post_raw(r: &Router, query: &str, cmd: &Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/ingress/webcheck{query}"))
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap();
    let resp = r.clone().oneshot(req).await.expect("router answers");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).expect("a JSON answer"),
    )
}

async fn post_ok(r: &Router, query: &str, cmd: &Value) -> Value {
    let (status, v) = post_raw(r, query, cmd).await;
    assert_eq!(status, StatusCode::OK, "expected accepted: {cmd} -> {v}");
    assert_eq!(v["ok"], true, "{v}");
    v
}

fn command(command_type: &str, idem: &str, payload: Value) -> Value {
    json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    })
}

fn totals_only(sale: u64, ret: u64) -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": sale, "return_kopecks": ret}})
}

/// A cash sale of one good priced `kop` (group 1).
fn cash_sale(idem: &str, kop: u64) -> Value {
    command(
        "SELL",
        idem,
        json!({
            "direction": "SALE",
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": kop,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
            "payments": [{"type": "CASH", "amount_kopecks": kop}],
            "totals": {"sale_kopecks": kop, "return_kopecks": 0},
        }),
    )
}

/// The X report's drawer.
async fn x_drawer(r: &Router, idem: &str) -> i64 {
    let x = post_ok(r, "", &command("X_REPORT", idem, totals_only(0, 0))).await;
    x["cash_on_hand_kop"].as_i64().expect("cash_on_hand_kop")
}

/// The printed «ГОТІВКА У СЕЙФІ» line of an answer's print block (spaces collapsed).
fn cash_in_safe_line(answer: &Value) -> String {
    answer["print"]["lines"]
        .as_array()
        .unwrap_or_else(|| panic!("a print block: {answer}"))
        .iter()
        .map(|l| {
            l.as_str()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .find(|l| l.starts_with("ГОТІВКА У СЕЙФІ"))
        .unwrap_or_else(|| panic!("no «ГОТІВКА У СЕЙФІ» line: {answer}"))
}

/// `(state, cash_balance_kop, opening_cash_mode)` of every shift, in creation order.
async fn shifts(s: &Stand) -> Vec<(String, i64, String)> {
    sqlx::query_as(
        "SELECT state, cash_balance_kop, opening_cash_mode FROM shifts \
         WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

async fn assert_clean(s: &Stand) {
    let v = prro::db::invariant_scan::scan(s.db()).await.unwrap();
    assert!(v.is_empty(), "invariant_scan is clean: {v:#?}");
}

/// RESET, at the register's REST listener: after yesterday's 150.00 cash sale and its Z, the new
/// shift's X shows 0, a 150.00 withdrawal is refused `CASH_INSUFFICIENT` before the inbox, a
/// morning deposit allows it; the Z of the new shift prints only its own cash in the safe.
#[tokio::test]
async fn reset_the_x_the_cash_out_guard_and_the_z_count_only_the_shifts_cash() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post_ok(&r, "", &command("SHIFT_OPEN", "open-1", totals_only(0, 0))).await;
    post_ok(&r, "", &cash_sale("sale-1", 15000)).await;
    let z1 = post_ok(
        &r,
        "?print=1&width=40",
        &command("Z_REPORT", "z-1", totals_only(0, 0)),
    )
    .await;
    assert_eq!(cash_in_safe_line(&z1), "ГОТІВКА У СЕЙФІ 150.00");
    post_ok(&r, "", &command("SHIFT_OPEN", "open-2", totals_only(0, 0))).await;
    assert_eq!(
        x_drawer(&r, "x-1").await,
        0,
        "yesterday's cash is not in the drawer"
    );

    let inbox_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox")
        .fetch_one(s.db())
        .await
        .unwrap();
    let (status, v) = post_raw(
        &r,
        "",
        &command("SERVICE_OUT", "out-1", totals_only(0, 15000)),
    )
    .await;
    assert_eq!(
        (status, v["error_code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("CASH_INSUFFICIENT")),
        "{v}"
    );
    let inbox_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox")
        .fetch_one(s.db())
        .await
        .unwrap();
    assert_eq!(inbox_after, inbox_before, "refused before the inbox");

    // The morning float, a sale, the withdrawal.
    post_ok(
        &r,
        "",
        &command("SERVICE_IN", "in-1", totals_only(15000, 0)),
    )
    .await;
    assert_eq!(x_drawer(&r, "x-2").await, 15000);
    post_ok(&r, "", &cash_sale("sale-2", 15000)).await;
    post_ok(
        &r,
        "",
        &command("SERVICE_OUT", "out-2", totals_only(0, 15000)),
    )
    .await;
    assert_eq!(x_drawer(&r, "x-3").await, 15000);

    let z2 = post_ok(
        &r,
        "?print=1&width=40",
        &command("Z_REPORT", "z-2", totals_only(0, 0)),
    )
    .await;
    assert_eq!(
        cash_in_safe_line(&z2),
        "ГОТІВКА У СЕЙФІ 150.00",
        "the shift's own cash — not 300.00 with yesterday's"
    );
    assert_eq!(
        shifts(&s).await,
        vec![
            ("CLOSED".to_string(), 15000, "RESET".to_string()),
            ("CLOSED".to_string(), 15000, "RESET".to_string()),
        ]
    );
    assert_clean(&s).await;
}

/// CARRY, set on the settings page between the shifts: the next shift opens with yesterday's
/// 150.00 — the X shows it, and the Z's safe counts it (150.00 carried + 150.00 sold − 150.00
/// withdrawn; on a RESET register the same day would print 0.00).
#[tokio::test]
async fn carry_set_on_the_page_the_next_shift_carries_the_drawer() {
    let s = stand().await;
    let r = ingress(&s);
    post_ok(&r, "", &command("SHIFT_OPEN", "open-1", totals_only(0, 0))).await;
    post_ok(&r, "", &cash_sale("sale-1", 15000)).await;
    post_ok(&r, "", &command("Z_REPORT", "z-1", totals_only(0, 0))).await;

    let (cookie, csrf) = sign_in(&s.router).await;
    let resp = send(
        &s.router,
        post(
            &format!("/kasa/{FN}/nalashtuvannia/zalyshok-hotivky"),
            Some(&cookie),
            &[("csrf", &csrf), ("mode", "carry")],
        ),
    )
    .await;
    assert_eq!(resp.status.as_u16(), 200, "{}", visible_text(&resp.body));

    post_ok(&r, "", &command("SHIFT_OPEN", "open-2", totals_only(0, 0))).await;
    assert_eq!(x_drawer(&r, "x-1").await, 15000);
    post_ok(&r, "", &cash_sale("sale-2", 15000)).await;
    post_ok(
        &r,
        "",
        &command("SERVICE_OUT", "out-1", totals_only(0, 15000)),
    )
    .await;
    let z2 = post_ok(
        &r,
        "?print=1&width=40",
        &command("Z_REPORT", "z-2", totals_only(0, 0)),
    )
    .await;
    assert_eq!(cash_in_safe_line(&z2), "ГОТІВКА У СЕЙФІ 150.00");
    assert_eq!(
        shifts(&s).await,
        vec![
            ("CLOSED".to_string(), 15000, "RESET".to_string()),
            ("CLOSED".to_string(), 15000, "CARRY".to_string()),
        ]
    );
    assert_clean(&s).await;
}

/// The settings page: the section, the default checked, a change with its message, the audit row
/// with the previous mode, and a form without a choice refused with nothing written.
#[tokio::test]
async fn the_settings_page_shows_and_changes_the_mode_and_audits_it() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(
        &s.router,
        get(&format!("/kasa/{FN}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200);
    assert!(page.body.contains("<h2>Залишок готівки між змінами</h2>"));
    assert!(
        page.body.contains("value=\"reset\" checked>"),
        "no row: «обнуляти» is in force"
    );
    assert!(visible_text(&page.body).contains("Діє з наступного відкриття зміни"));

    let action = format!("/kasa/{FN}/nalashtuvannia/zalyshok-hotivky");
    let r = send(
        &s.router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", &csrf), ("mode", "carry")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains(
        "Залишок готівки переноситиметься в наступну зміну. Діє з наступного відкриття зміни."
    ));
    assert!(
        r.body.contains("value=\"carry\" checked>"),
        "the page shows the new mode"
    );
    assert_eq!(
        cash_carry_settings::get(s.db(), FN).await.unwrap(),
        CashCarryMode::Carry
    );

    // No choice: refused, nothing written.
    let r = send(&s.router, post(&action, Some(&cookie), &[("csrf", &csrf)])).await;
    assert_eq!(r.status.as_u16(), 400);
    assert!(visible_text(&r.body).contains("переносити чи обнуляти"));
    let r = send(
        &s.router,
        post(&action, Some(&cookie), &[("csrf", &csrf), ("mode", "keep")]),
    )
    .await;
    assert_eq!(r.status.as_u16(), 400);

    // Back to reset.
    let r = send(
        &s.router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", &csrf), ("mode", "reset")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200);
    assert!(visible_text(&r.body).contains("обнулятиметься на початку кожної зміни"));

    let rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT actor, event_payload_json FROM audit_log WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(EVENT)
    .fetch_all(s.db())
    .await
    .unwrap();
    assert_eq!(
        rows.len(),
        2,
        "one row per change; the refused forms wrote none"
    );
    assert_eq!(rows[0].0.as_deref(), Some("admin_ui"));
    let first: Value = serde_json::from_str(&rows[0].1).unwrap();
    assert_eq!(first["fn"], FN);
    assert_eq!(first["mode"], "carry");
    assert_eq!(first["previous"], "reset");
    assert_eq!(
        first["previous_set"], false,
        "the previous mode was the default"
    );
    let second: Value = serde_json::from_str(&rows[1].1).unwrap();
    assert_eq!(second["mode"], "reset");
    assert_eq!(second["previous"], "carry");
    assert_eq!(second["previous_set"], true);
    // The register's journal names the event in words.
    assert_eq!(
        prro::admin_ui::glossary::audit_event(EVENT),
        Some("змінено залишок готівки між змінами")
    );
}

/// The service function's refusals: an empty or unknown register writes nothing.
#[tokio::test]
async fn the_setting_refuses_an_unknown_register() {
    let s = stand_with(false).await;
    assert!(matches!(
        set_cash_carry_by(s.db(), "  ", CashCarryMode::Carry, None).await,
        Err(CfgAdminError::EmptyArgument("fn"))
    ));
    assert!(matches!(
        set_cash_carry_by(s.db(), "4999999999", CashCarryMode::Carry, None).await,
        Err(CfgAdminError::FiscalNumberNotInConfig(_))
    ));
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cash_carry_settings")
        .fetch_one(s.db())
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// `prro admin set-cash-carry --config … --fn … --mode carry|reset`: through the config file, the
/// lock taken and released; a bad mode is a usage error (exit 64) before anything is opened.
#[tokio::test]
async fn the_command_line_sets_the_mode_through_the_config_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("prro.toml");
    let text = config_toml(dir.path());
    std::fs::write(&cfg_path, &text).expect("write config");
    // Migrate both databases and register the register, then stop: the command takes the lock.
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

    let bad = run_set_cash_carry(&cfg_path, FN.to_string(), "keep")
        .await
        .expect_err("a bad mode");
    assert!(
        matches!(&bad, CfgAdminError::InvalidCashCarryMode(m) if m == "keep"),
        "{bad:?}"
    );
    assert_eq!(bad.exit_code(), 64);

    run_set_cash_carry(&cfg_path, FN.to_string(), "carry")
        .await
        .expect("set carry");
    // A second run reaches the database again (the lock was released).
    run_set_cash_carry(&cfg_path, FN.to_string(), "reset")
        .await
        .expect("set reset");

    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .expect("reopen");
    assert_eq!(
        cash_carry_settings::get_stored(&pool, FN).await.unwrap(),
        Some(CashCarryMode::Reset)
    );
    let rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT actor, event_payload_json FROM audit_log WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(EVENT)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, None, "the command line's actor");
    let last: Value = serde_json::from_str(&rows[1].1).unwrap();
    assert_eq!(last["mode"], "reset");
    assert_eq!(last["previous"], "carry");
    pool.close().await;
}
