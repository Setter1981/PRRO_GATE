//! "Is the shift closed?" and the change of a tax group or a payment form are ONE step: a shift
//! that opens, or a document that is made, in between refuses the change and nothing is written —
//! every setter, from the command line and from the admin page. (That a shift not closed BEFORE the
//! change refuses it: `tax_change_closed_shift_only.rs`, `payment_form_change_closed_shift_only.rs`;
//! the same step over the register's real sale and Z: `replay_before_state_guards.rs`.)

mod admin_ui_common;
mod admin_ui_write_common;

use std::collections::HashSet;
use std::time::Duration;

use admin_ui_common::{post, send, visible_text};
use admin_ui_write_common::*;
use axum::http::StatusCode;
use prro::admin_w4_z0::{self as cli, AddFnArgs, AddTaxGroupArgs, CfgAdminError};

/// The group and the form under test: beside the register's default ones.
const TX: i64 = 31;
const FORM: i64 = 12;

#[derive(Clone, Copy, Debug)]
enum Setter {
    RateChange,
    GroupRemoval,
    FormChange,
    FormRemoval,
}

const SETTERS: [Setter; 4] = [
    Setter::RateChange,
    Setter::GroupRemoval,
    Setter::FormChange,
    Setter::FormRemoval,
];

/// What uses the settings, written by somebody else while the change waits.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    ShiftOpened,
    DocumentMade,
}

async fn a_register() -> WUi {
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
    cli::add_tax_group(
        &ui.main,
        &ui.secure,
        AddTaxGroupArgs {
            fn_id: FN_A.into(),
            tx_num: TX,
            letter: "Щ".into(),
            dtpr: 0.0,
            txpr: 20.0,
            txal: 0,
        },
    )
    .await
    .unwrap();
    cli::add_payment_method(
        &ui.main,
        &ui.secure,
        &HashSet::new(),
        FN_A,
        FORM,
        "Картка Б",
        false,
    )
    .await
    .unwrap();
    ui
}

/// The setter as the command line runs it.
async fn by_command_line(ui: &WUi, setter: Setter) -> Result<(), CfgAdminError> {
    let (main, secure, none) = (&ui.main, &ui.secure, HashSet::new());
    match setter {
        Setter::RateChange => {
            cli::update_tax_rate(main, secure, FN_A, TX, None, Some(7.0), None).await
        }
        Setter::GroupRemoval => cli::remove_tax_group(main, secure, FN_A, TX).await,
        Setter::FormChange => {
            cli::update_payment_method(main, secure, &none, FN_A, FORM, Some("Інша"), Some(true))
                .await
        }
        Setter::FormRemoval => cli::remove_payment_method(main, secure, &none, FN_A, FORM).await,
    }
}

/// The setter's button on the settings page: `(the status, what the page says)`.
async fn by_page(ui: &WUi, setter: Setter, cookie: &str, csrf: &str) -> (StatusCode, String) {
    let base = format!("/kasa/{FN_A}/nalashtuvannia");
    let (path, field) = match setter {
        Setter::RateChange => (format!("{base}/podatky/{TX}"), Some(("txpr", "7"))),
        Setter::GroupRemoval => (format!("{base}/podatky/{TX}/vydalyty"), None),
        Setter::FormChange => (format!("{base}/oplaty/{FORM}"), Some(("name", "Інша"))),
        Setter::FormRemoval => (format!("{base}/oplaty/{FORM}/vydalyty"), None),
    };
    let mut form = vec![("csrf", csrf)];
    form.extend(field);
    let r = send(&ui.router, post(&path, Some(cookie), &form)).await;
    (r.status, visible_text(&r.body))
}

/// Everything the setters change, and what they leave in the journal.
async fn settings(ui: &WUi) -> String {
    format!(
        "{:?} {:?} {}",
        cli::list_tax_groups(&ui.secure, FN_A).await.unwrap(),
        cli::list_payment_methods(&ui.secure, FN_A).await.unwrap(),
        audit_rows(&ui.main).await.len()
    )
}

/// `change`, while another writer of the main database commits `meanwhile`: the change starts when
/// the row is written and not committed yet, so a look outside the write lock sees nothing of it.
async fn over<T>(
    ui: &WUi,
    meanwhile: Meanwhile,
    change: impl std::future::Future<Output = T>,
) -> T {
    let mut writer = ui.main.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *writer)
        .await
        .unwrap();
    match meanwhile {
        Meanwhile::ShiftOpened => sqlx::query(
            "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
                opened_by_cashier_id) VALUES (randomblob(16), ?, 'OPENED', 'ONLINE', 0, 'c-1')",
        ),
        // The BEGIN of an offline session: a document with no shift.
        Meanwhile::DocumentMade => sqlx::query(
            "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, doc_type, state, \
                lnd, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
                payload_sha256_canonical) \
             VALUES (randomblob(16), randomblob(16), ?, 'OFFLINE_SESSION_BEGIN', 'PREPARED', \
                1, 'b', 't', 'OFFLINE', '2026-12-26T10:00:00Z', '{}', randomblob(32))",
        ),
    }
    .bind(FN_A)
    .execute(&mut *writer)
    .await
    .unwrap();
    let (changed, ()) = tokio::join!(change, async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        sqlx::query("COMMIT").execute(&mut *writer).await.unwrap();
    });
    changed
}

#[tokio::test]
async fn a_shift_opened_meanwhile_refuses_every_setter_from_the_command_line() {
    for setter in SETTERS {
        let ui = a_register().await;
        let before = settings(&ui).await;
        let err = over(&ui, Meanwhile::ShiftOpened, by_command_line(&ui, setter))
            .await
            .expect_err("refused");
        match setter {
            Setter::RateChange | Setter::GroupRemoval => assert!(
                matches!(&err, CfgAdminError::TaxChangeWithShiftNotClosed(f, s) if f == FN_A && s == "OPENED"),
                "{setter:?}: {err:?}"
            ),
            Setter::FormChange | Setter::FormRemoval => assert!(
                matches!(&err, CfgAdminError::PaymentFormChangeWithShiftNotClosed(f, s) if f == FN_A && s == "OPENED"),
                "{setter:?}: {err:?}"
            ),
        }
        assert_eq!(settings(&ui).await, before, "{setter:?}: nothing written");
    }
}

#[tokio::test]
async fn a_shift_opened_meanwhile_refuses_every_setter_from_the_page() {
    for setter in SETTERS {
        let ui = a_register().await;
        let (cookie, csrf) = sign_in(&ui.router).await;
        let before = settings(&ui).await;
        let change = by_page(&ui, setter, &cookie, &csrf);
        let (status, text) = over(&ui, Meanwhile::ShiftOpened, change).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{setter:?}: {text}");
        assert_eq!(settings(&ui).await, before, "{setter:?}: nothing written");
    }
}

#[tokio::test]
async fn a_document_made_meanwhile_refuses_every_setter() {
    for setter in SETTERS {
        let ui = a_register().await;
        let (cookie, csrf) = sign_in(&ui.router).await;
        let before = settings(&ui).await;
        let err = over(&ui, Meanwhile::DocumentMade, by_command_line(&ui, setter))
            .await
            .expect_err("refused");
        assert!(
            matches!(&err, CfgAdminError::ChangeWithDocumentNotFinished(f, _) if f == FN_A),
            "{setter:?}: {err:?}"
        );
        let (status, text) = by_page(&ui, setter, &cookie, &csrf).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{setter:?}: {text}");
        assert!(
            text.contains("документ № 1 (стан PREPARED"),
            "{setter:?}: {text}"
        );
        assert_eq!(settings(&ui).await, before, "{setter:?}: nothing written");
    }
}

/// The secure database refuses the write after the look: neither database changes, and the main one
/// is not left locked.
#[tokio::test]
async fn a_failed_write_leaves_both_databases_as_they_were() {
    for setter in SETTERS {
        let ui = a_register().await;
        let before = settings(&ui).await;
        for table in ["tax_groups", "payment_methods"] {
            sqlx::query(&format!(
                "CREATE TRIGGER no_{table} BEFORE UPDATE ON {table} \
                 BEGIN SELECT RAISE(ABORT, 'the disk is full'); END"
            ))
            .execute(&ui.secure)
            .await
            .unwrap();
        }
        let err = by_command_line(&ui, setter).await.expect_err("not written");
        assert!(
            matches!(&err, CfgAdminError::Infrastructure(e) if e.contains("the disk is full")),
            "{setter:?}: {err:?}"
        );
        assert_eq!(settings(&ui).await, before, "{setter:?}");
        for table in ["tax_groups", "payment_methods"] {
            sqlx::query(&format!("DROP TRIGGER no_{table}"))
                .execute(&ui.secure)
                .await
                .unwrap();
        }
        by_command_line(&ui, setter)
            .await
            .expect("the next one is made");
        assert_ne!(settings(&ui).await, before, "{setter:?}");
    }
}
