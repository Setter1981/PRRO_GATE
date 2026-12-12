//! The admin page's cashiers of a register: each with his key, a "new key" form and a
//! "remove" step — THE functions of `prro admin renew-operator-key` / `remove-operator`
//! (`prro::cashier_keys`), behind the page's PIN session and CSRF token.

mod admin_ui_common;
mod admin_ui_write_common;

use admin_ui_common::{get, post, send, visible_text};
use admin_ui_write_common::*;
use axum::http::StatusCode;
use prro::admin_w4_z0::{add_fn, AddFnArgs};
use sqlx::SqlitePool;

const PASSWORD: &str = "Kv1t-Pass-90417";
const INN: &str = "3456789012";
const OTHER: &str = "4567890123";

async fn add_register(main: &SqlitePool, secure: &SqlitePool, fiscal_number: &str) {
    let new = AddFnArgs {
        fiscal_number: fiscal_number.into(),
        tax_number: "12345678".into(),
        fiscal_mode: "test".into(),
        vat_payer_inn: None,
        org_name: None,
        point_name: None,
        org_address: None,
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    }
    .into_new_fn_config()
    .unwrap();
    add_fn(main, secure, &new).await.unwrap();
}

/// A register with two cashiers on one key file (the page's key loader is the real one).
async fn two_cashiers(ui: &WUi) -> String {
    two_cashiers_on(ui, FN_A).await
}

async fn two_cashiers_on(ui: &WUi, fiscal_number: &str) -> String {
    add_register(&ui.main, &ui.secure, fiscal_number).await;
    let key_path = ui.dir.path().join("cashier.jks");
    std::fs::write(&key_path, cashier_jks(PASSWORD)).unwrap();
    let key_path = key_path.display().to_string();
    for inn in [INN, OTHER] {
        prro::admin::register_operator(
            &ui.main,
            &ui.secure,
            &NoNetwork,
            &prro::runtime::key_loader::JksOperatorKeyLoader,
            prro::admin::AddOperatorInput {
                operator_id: inn.into(),
                name: format!("Касир {inn}"),
                key_path: key_path.clone(),
                fiscal_number: fiscal_number.into(),
                password: zeroize::Zeroizing::new(PASSWORD.as_bytes().to_vec()),
            },
            while_valid(),
            None,
        )
        .await
        .expect("registered");
    }
    key_path
}

async fn active(secure: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT operator_id FROM operators WHERE is_active = 1 ORDER BY id")
        .fetch_all(secure)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_page_lists_each_cashier_with_a_new_key_form_and_a_remove_step() {
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    let (cookie, _csrf) = sign_in(&ui.router).await;
    let page = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/kasyr"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    let text = visible_text(&page.body);
    assert!(text.contains("Касири каси"), "{text}");
    for inn in [INN, OTHER] {
        assert!(page
            .body
            .contains(&format!("action=\"/kasa/{FN_A}/kasyr/{inn}/klyuch\"")));
        assert!(page
            .body
            .contains(&format!("href=\"/kasa/{FN_A}/kasyr/{inn}/vyluchennia\"")));
    }
    assert!(
        text.contains("5-ПРРО"),
        "the page says the owner registers the key"
    );
    assert!(!page.body.contains(PASSWORD));
}

/// The real test key's certificate does not name the cashier's tax number as a renewed key
/// must: refused in words, nothing staged — through the command line's function.
#[tokio::test]
async fn a_key_that_cannot_be_shown_to_be_the_cashiers_is_refused_in_words() {
    let ui = wui_at(while_valid()).await;
    let key_path = two_cashiers(&ui).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = send(
        &ui.router,
        multipart(
            &format!("/kasa/{FN_A}/kasyr/{INN}/klyuch"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("key_path", &key_path),
                ("password", PASSWORD),
            ],
            None,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let text = visible_text(&r.body);
    assert!(
        text.contains("податковий номер")
            || text.contains("іншій особі")
            || text.contains("той самий ключ"),
        "{text}"
    );
    let staged: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM operators WHERE next_key_path IS NOT NULL")
            .fetch_one(&ui.secure)
            .await
            .unwrap();
    assert_eq!(staged, 0);
    assert!(audit_rows(&ui.main)
        .await
        .iter()
        .all(|row| row.2 != "ADMIN_OPERATOR_NEXT_KEY_STAGED"));
}

#[tokio::test]
async fn a_cashier_is_removed_after_the_confirmation_and_the_last_one_is_not() {
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let path = format!("/kasa/{FN_A}/kasyr/{INN}/vyluchennia");

    // The confirmation step changes nothing.
    let confirm = send(&ui.router, get(&path, Some(&cookie))).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(visible_text(&confirm.body).contains("Так, вилучити касира"));
    assert_eq!(active(&ui.secure).await, vec![INN, OTHER]);

    // Without the form's token: refused, nothing changed.
    let forged = send(&ui.router, post(&path, Some(&cookie), &[("csrf", "nope")])).await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    assert_eq!(active(&ui.secure).await, vec![INN, OTHER]);

    let done = send(&ui.router, post(&path, Some(&cookie), &[("csrf", &csrf)])).await;
    assert_eq!(done.status, StatusCode::OK, "{}", visible_text(&done.body));
    let text = visible_text(&done.body);
    assert!(text.contains("Касира вилучено"), "{text}");
    // He was the primary: the other one is now.
    assert!(text.contains(OTHER), "{text}");
    assert_eq!(active(&ui.secure).await, vec![OTHER]);
    let removed: Vec<_> = audit_rows(&ui.main)
        .await
        .into_iter()
        .filter(|row| row.2 == "ADMIN_OPERATOR_REMOVED")
        .collect();
    assert_eq!(removed.len(), 1);
    assert_eq!(
        removed[0].4.as_deref(),
        Some("admin_ui"),
        "the page's actor"
    );

    // The last cashier of the register is not removed.
    let last = format!("/kasa/{FN_A}/kasyr/{OTHER}/vyluchennia");
    let r = send(&ui.router, post(&last, Some(&cookie), &[("csrf", &csrf)])).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("останній касир"));
    assert_eq!(active(&ui.secure).await, vec![OTHER]);
}

// ── the register's primary ─────────────────────────────────────────────────

async fn primary_of(secure: &SqlitePool, fiscal_number: &str) -> String {
    prro::db::repositories::operators::find_by_fiscal_number(secure, fiscal_number)
        .await
        .unwrap()
        .unwrap()
        .operator_id
}

/// The page and the command line's function make the same change with the same audit rows
/// (bar the register and the actor).
#[tokio::test]
async fn make_primary_on_the_page_is_the_command_lines_function() {
    let ui = wui_at(while_valid()).await;
    two_cashiers_on(&ui, FN_A).await;
    two_cashiers_on(&ui, FN_B).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let path = format!("/kasa/{FN_A}/kasyr/{OTHER}/osnovnyi");

    let list = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/kasyr"), Some(&cookie)),
    )
    .await;
    assert!(
        list.body.contains(&format!("href=\"{path}\"")),
        "a link for the non-primary"
    );
    let confirm = send(&ui.router, get(&path, Some(&cookie))).await;
    assert!(visible_text(&confirm.body).contains("Так, зробити основним"));
    assert_eq!(
        primary_of(&ui.secure, FN_A).await,
        INN,
        "the confirmation changes nothing"
    );

    let before = audit_rows(&ui.main).await.len();
    let done = send(&ui.router, post(&path, Some(&cookie), &[("csrf", &csrf)])).await;
    assert_eq!(done.status, StatusCode::OK, "{}", visible_text(&done.body));
    assert_eq!(primary_of(&ui.secure, FN_A).await, OTHER);
    let by_page = audit_after(&ui.main, before).await;

    let before = audit_rows(&ui.main).await.len();
    prro::cashier_keys::set_primary(
        &ui.main,
        &ui.secure,
        FN_B,
        OTHER,
        prro::cashier_keys::Lease::Held,
        false,
        None,
    )
    .await
    .expect("the command line's function");
    assert_eq!(primary_of(&ui.secure, FN_B).await, OTHER);
    let by_cli = audit_after(&ui.main, before).await;

    assert_eq!(by_page.len(), 1);
    assert_eq!(by_page.len(), by_cli.len());
    for (p, c) in by_page.iter().zip(&by_cli) {
        assert_eq!((&p.0, &p.2, &p.3, &p.5), (&c.0, &c.2, &c.3, &c.5));
        assert_eq!(p.2, "PRIMARY_OPERATOR_CHANGED");
        assert_eq!((p.4.as_deref(), c.4.as_deref()), (Some("admin_ui"), None));
    }

    // Already the primary: refused in words.
    let again = send(&ui.router, post(&path, Some(&cookie), &[("csrf", &csrf)])).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&again.body).contains("уже основний"));
}

/// With the register's shift open the change is staged, shown, and can be cancelled.
#[tokio::test]
async fn with_a_shift_open_the_page_shows_the_staged_primary_and_cancels_it() {
    use prro::db::models::enums::{NodeMode, ShiftState};
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    prro::db::repositories::node_state::upsert_initial(
        &ui.main,
        FN_A,
        NodeMode::Online,
        ShiftState::Opened,
        1,
    )
    .await
    .unwrap();
    let (cookie, csrf) = sign_in(&ui.router).await;
    let path = format!("/kasa/{FN_A}/kasyr/{OTHER}/osnovnyi");
    let done = send(&ui.router, post(&path, Some(&cookie), &[("csrf", &csrf)])).await;
    assert_eq!(done.status, StatusCode::OK);
    assert!(visible_text(&done.body).contains("після її закриття"));
    assert_eq!(
        primary_of(&ui.secure, FN_A).await,
        INN,
        "not while the shift is open"
    );

    let list = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/kasyr"), Some(&cookie)),
    )
    .await;
    assert!(visible_text(&list.body).contains("Стане основним після закриття зміни"));
    let cancel = format!("/kasa/{FN_A}/kasyr-osnovnyi/skasuvannia");
    assert!(list.body.contains(&format!("action=\"{cancel}\"")));

    let forged = send(
        &ui.router,
        post(&cancel, Some(&cookie), &[("csrf", "nope")]),
    )
    .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    let r = send(&ui.router, post(&cancel, Some(&cookie), &[("csrf", &csrf)])).await;
    assert!(visible_text(&r.body).contains("скасовано"));
    assert!(
        prro::db::repositories::operators::staged_primary(&ui.secure, FN_A)
            .await
            .unwrap()
            .is_none()
    );
    assert!(audit_rows(&ui.main)
        .await
        .iter()
        .any(|row| row.2 == "ADMIN_PRIMARY_OPERATOR_STAGE_CANCELLED"
            && row.4.as_deref() == Some("admin_ui")));
}
