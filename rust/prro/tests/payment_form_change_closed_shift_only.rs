//! Operator 2026-12-20: an EXISTING payment form is changed (its name or its kind) or removed
//! only while the register has no shift that is not closed — the tax groups' rule
//! (`tax_change_closed_shift_only.rs`) for the payment forms. The guard is in the shared
//! settings functions (`update_payment_method_by`, `remove_payment_method_by`), so the command
//! line (`update-payment`, `remove-payment`) and the admin page refuse alike. A refusal changes
//! nothing and audits nothing; adding a NEW form stays allowed at any time.

mod admin_ui_common;
mod admin_ui_write_common;

use std::collections::HashSet;

use admin_ui_common::{post, send, visible_text};
use admin_ui_write_common::*;
use axum::http::StatusCode;
use prro::admin_w4_z0::{self as cli, AddFnArgs, CfgAdminError};
use prro::db::models::enums::FiscalMode;
use prro::db::models::ids::ShiftId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, shifts};
use prro::db::{open_pool, open_secure_pool};
use sqlx::SqlitePool;

const FN: &str = "4000000071";

struct Pools {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    secure: SqlitePool,
}

fn no_rest_listener() -> HashSet<String> {
    HashSet::new()
}

/// A register with one payment form, № 5 «Картка», cashless.
async fn register_with_one_payment_form() -> Pools {
    let dir = tempfile::tempdir().unwrap();
    let main = open_pool(&dir.path().join("prro.db")).await.unwrap();
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .unwrap();
    fn_cfg::insert(
        &main,
        &fn_cfg::NewFnConfig {
            fiscal_number: FN.to_string(),
            tax_number: "12345678".to_string(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 50,
            max_offline_codes: 1000,
        },
    )
    .await
    .unwrap();
    cli::add_payment_method(&main, &secure, &no_rest_listener(), FN, 5, "Картка", false)
        .await
        .unwrap();
    Pools {
        _dir: dir,
        main,
        secure,
    }
}

/// A shift of `fiscal_number` in `state` (test-only direct state write).
async fn shift_in(main: &SqlitePool, fiscal_number: &str, state: &str) {
    shifts::insert_created(
        main,
        ShiftId::new(),
        fiscal_number,
        "ONLINE",
        "cashier-1",
        0,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE shifts SET state = ? WHERE fiscal_number = ?")
        .bind(state)
        .bind(fiscal_number)
        .execute(main)
        .await
        .unwrap();
}

async fn audit_count(main: &SqlitePool, event: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event)
        .fetch_one(main)
        .await
        .unwrap()
}

async fn forms(pools: &Pools) -> Vec<(i64, String, bool)> {
    cli::list_payment_methods(&pools.secure, FN)
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.pay_index, p.name, p.iscash))
        .collect()
}

async fn rename(pools: &Pools) -> Result<(), CfgAdminError> {
    cli::update_payment_method(
        &pools.main,
        &pools.secure,
        &no_rest_listener(),
        FN,
        5,
        Some("Картка ПриватБанку"),
        None,
    )
    .await
}

async fn change_kind(pools: &Pools) -> Result<(), CfgAdminError> {
    cli::update_payment_method(
        &pools.main,
        &pools.secure,
        &no_rest_listener(),
        FN,
        5,
        None,
        Some(true),
    )
    .await
}

async fn removal(pools: &Pools) -> Result<(), CfgAdminError> {
    cli::remove_payment_method(&pools.main, &pools.secure, &no_rest_listener(), FN, 5).await
}

#[tokio::test]
async fn with_a_shift_not_closed_an_existing_form_is_not_changed_and_stays() {
    for state in [
        "CREATED",
        "OPENING",
        "OPENED",
        "OPENED_LOCAL_PENDING_DRAIN",
        "CLOSING_LOCAL_PENDING_DRAIN",
        "CLOSING",
        "REQUIRES_MANUAL_RECONCILIATION",
    ] {
        let pools = register_with_one_payment_form().await;
        shift_in(&pools.main, FN, state).await;

        for (what, err) in [
            ("the name", rename(&pools).await.expect_err(state)),
            ("the kind", change_kind(&pools).await.expect_err(state)),
            ("the removal", removal(&pools).await.expect_err(state)),
        ] {
            assert!(
                matches!(&err, CfgAdminError::PaymentFormChangeWithShiftNotClosed(f, s) if f == FN && s == state),
                "{state}, {what}: {err:?}"
            );
        }

        assert_eq!(
            forms(&pools).await,
            vec![(5, "Картка".to_string(), false)],
            "{state}: the form is unchanged and still there"
        );
        assert_eq!(
            audit_count(&pools.main, "ADMIN_PAYMENT_METHOD_UPDATED").await,
            0
        );
        assert_eq!(
            audit_count(&pools.main, "ADMIN_PAYMENT_METHOD_REMOVED").await,
            0
        );
    }
}

#[tokio::test]
async fn with_no_shift_or_a_closed_one_the_form_changes_and_can_be_removed() {
    for state in [None, Some("CLOSED"), Some("ERROR")] {
        let pools = register_with_one_payment_form().await;
        if let Some(state) = state {
            shift_in(&pools.main, FN, state).await;
        }
        rename(&pools).await.expect("rename allowed");
        change_kind(&pools).await.expect("kind change allowed");
        assert_eq!(
            forms(&pools).await,
            vec![(5, "Картка ПриватБанку".to_string(), true)],
            "{state:?}"
        );
        removal(&pools).await.expect("removal allowed");
        assert!(forms(&pools).await.is_empty(), "{state:?}");
        assert_eq!(
            audit_count(&pools.main, "ADMIN_PAYMENT_METHOD_UPDATED").await,
            2
        );
        assert_eq!(
            audit_count(&pools.main, "ADMIN_PAYMENT_METHOD_REMOVED").await,
            1
        );
    }
}

#[tokio::test]
async fn a_new_payment_form_can_be_added_during_an_open_shift() {
    let pools = register_with_one_payment_form().await;
    shift_in(&pools.main, FN, "OPENED").await;
    cli::add_payment_method(
        &pools.main,
        &pools.secure,
        &no_rest_listener(),
        FN,
        6,
        "Сертифікат",
        false,
    )
    .await
    .expect("adding a form is not a change of an existing one");
    assert_eq!(forms(&pools).await.len(), 2);
    assert_eq!(
        audit_count(&pools.main, "ADMIN_PAYMENT_METHOD_ADDED").await,
        2
    );
}

#[test]
fn the_refusal_names_the_register_and_the_state() {
    let text =
        CfgAdminError::PaymentFormChangeWithShiftNotClosed(FN.into(), "OPENED".into()).to_string();
    assert!(
        text.contains(FN)
            && text.contains("OPENED")
            && text.contains("payment form")
            && text.contains("Z report"),
        "{text}"
    );
}

// ── the admin page refuses through the same function ───────────────────────

#[tokio::test]
async fn the_admin_page_refuses_in_words_and_changes_nothing() {
    let ui = wui().await;
    let new = AddFnArgs {
        fiscal_number: FN_A.into(),
        tax_number: "12345678".into(),
        fiscal_mode: "test".into(),
        vat_payer_inn: None,
        org_name: None,
        point_name: None,
        org_address: None,
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 2,
        max_offline_codes: 40,
    }
    .into_new_fn_config()
    .unwrap();
    cli::add_fn(&ui.main, &ui.secure, &new).await.unwrap();
    // A form of its own, beside the register's default ones (1–4: Готівка, Картка, Кредит,
    // Сертифікат — a form's name is unique among the active ones).
    cli::add_payment_method(
        &ui.main,
        &ui.secure,
        &no_rest_listener(),
        FN_A,
        12,
        "Картка Б",
        false,
    )
    .await
    .unwrap();
    shift_in(&ui.main, FN_A, "OPENED").await;

    let (cookie, csrf) = sign_in(&ui.router).await;
    let base = format!("/kasa/{FN_A}/nalashtuvannia");
    let before = audit_rows(&ui.main).await.len();
    let forms_before = cli::list_payment_methods(&ui.secure, FN_A).await.unwrap();
    for (path, fields) in [
        (
            format!("{base}/oplaty/12"),
            vec![("name", "Картка ПриватБанку")],
        ),
        (format!("{base}/oplaty/12/vydalyty"), vec![]),
    ] {
        let mut form = vec![("csrf", csrf.as_str())];
        form.extend(fields);
        let r = send(&ui.router, post(&path, Some(&cookie), &form)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(
            visible_text(&r.body).contains("наявні форми оплати не змінюються і не видаляються"),
            "{path}: {}",
            r.body
        );
    }
    assert!(audit_after(&ui.main, before).await.is_empty());
    assert_eq!(
        cli::list_payment_methods(&ui.secure, FN_A).await.unwrap(),
        forms_before
    );

    // A NEW form is still added through the page.
    let r = send(
        &ui.router,
        post(
            &format!("{base}/oplaty"),
            Some(&cookie),
            &[
                ("csrf", csrf.as_str()),
                ("pay_index", "13"),
                ("name", "Подарунковий сертифікат"),
            ],
        ),
    )
    .await;
    assert_ne!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(
        cli::list_payment_methods(&ui.secure, FN_A)
            .await
            .unwrap()
            .len(),
        forms_before.len() + 1
    );
}
