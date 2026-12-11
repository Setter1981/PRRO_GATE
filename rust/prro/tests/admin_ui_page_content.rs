//! What the slice-C pages must carry for an operator to use them: the new-register form,
//! the session's CSRF token in every settings form (without it every change is refused),
//! the flags a register has, and a plain "not found" for a register the gateway does not
//! know. Mutation-gate teeth for admin slice C (#468).

mod admin_ui_common;
mod admin_ui_write_common;

use admin_ui_common::{get, send, visible_text};
use admin_ui_write_common::*;
use axum::http::StatusCode;
use prro::admin_w4_z0::{self as cfg, AddFnArgs};

async fn with_register(ui: &WUi) {
    let new = AddFnArgs {
        fiscal_number: FN_A.into(),
        tax_number: "12345678".into(),
        fiscal_mode: "test".into(),
        vat_payer_inn: None,
        org_name: Some("ТОВ Ромашка".into()),
        point_name: Some("Кіоск".into()),
        org_address: None,
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 2,
        max_offline_codes: 40,
    }
    .into_new_fn_config()
    .unwrap();
    cfg::add_fn(&ui.main, &ui.secure, &new).await.unwrap();
}

#[tokio::test]
async fn the_new_register_page_has_its_form() {
    let ui = wui().await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = send(&ui.router, get("/nova-kasa", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    for field in [
        "action=\"/nova-kasa\"",
        "name=\"fn\"",
        "name=\"tax_number\"",
        "name=\"fiscal_mode\" value=\"test\"",
        "name=\"fiscal_mode\" value=\"prod\"",
    ] {
        assert!(r.body.contains(field), "{field} missing:\n{}", r.body);
    }
    assert!(
        r.body.contains(&format!("name=\"csrf\" value=\"{csrf}\"")),
        "the form carries the session's token"
    );
}

#[tokio::test]
async fn every_settings_form_carries_the_sessions_token() {
    let ui = wui().await;
    with_register(&ui).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let forms = r.body.matches("<form method=\"post\"").count();
    let tokens = r
        .body
        .matches(&format!(
            "<input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">"
        ))
        .count();
    assert!(forms >= 4, "the settings page has its forms ({forms})");
    assert_eq!(tokens, forms, "one token per form");
}

#[tokio::test]
async fn a_registers_flags_are_listed_with_their_values() {
    let ui = wui().await;
    with_register(&ui).await;
    cfg::set_flag(&ui.main, &ui.secure, FN_A, "useecheckmegovua", "1")
        .await
        .unwrap();
    let (cookie, _) = sign_in(&ui.router).await;
    let r = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        r.body
            .contains("<input type=\"hidden\" name=\"name\" value=\"useecheckmegovua\">"),
        "the flag's own form:\n{}",
        r.body
    );
    assert!(visible_text(&r.body).contains("Прапорець"));
}

#[tokio::test]
async fn an_unknown_register_is_not_found_in_words() {
    let ui = wui().await;
    let (cookie, _) = sign_in(&ui.router).await;
    for path in ["/kasa/9999999999/kasyr"] {
        let r = send(&ui.router, get(path, Some(&cookie))).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}: {}", r.body);
        let text = visible_text(&r.body);
        assert!(
            text.contains("Касу не знайдено") && text.contains("9999999999"),
            "{path}: {text}"
        );
    }
}
