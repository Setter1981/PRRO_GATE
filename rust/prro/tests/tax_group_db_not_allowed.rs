//! Receipts in tax group `ДБ` (excise 7.5% with no VAT) are refused.
//!
//! Operator ruling 2026-12-07: «ДБ пока запрещаем». The reference register software refuses
//! the same group by its letter. The gateway looks the line's group up in the register's own
//! tax table and refuses by LETTER — before anything is minted, so no local number is spent
//! and no document is left behind.

use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::db::repositories::payment_methods::{insert as pm_insert, NewPaymentMethod};
use prro::db::repositories::tax_groups::{self, NewTaxGroup};
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::bootstrap::bootstrap_fn_defaults;
use prro::runtime::ingress::convert::{convert_to_signer_payload, ConvertError};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::seam::UnimplementedWritePath;
use serde_json::{json, Value};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

/// Both pools, the register's default tax table and payment forms seeded as `add-fn` does.
/// The register may sell excisable goods (migration 054) and every line carries a УКТ ЗЕД code,
/// so the excise groups of the table (`ГА`, `ГБ`) are judged by this guard alone.
async fn register() -> (tempfile::TempDir, SqlitePool, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open main");
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open secure");
    bootstrap_fn_defaults(&secure, FN).await.expect("defaults");
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&main)
    .await
    .expect("register");
    prro::admin_w4_z0::set_excise_sale_by(&main, FN, Some(true), None, None)
        .await
        .expect("excise sale allowed");
    (dir, main, secure)
}

/// A receipt of lines `(name, tax_group_1, tax_group_2)`, 10.00 each, paid in cash.
fn receipt(command_type: &str, lines: &[(&str, u8, u8)], dual: bool) -> CanonicalCommand {
    let total = 1000 * lines.len() as u64;
    let goods: Vec<Value> = lines
        .iter()
        .map(|(name, first, second)| {
            json!({"name": name, "quantity_milli": 1000, "price_kopecks": 1000,
                   "tax_group_1": first, "tax_group_2": second, "article_code": 42,
                   "uktzed": "2203001000"})
        })
        .collect();
    let is_return = command_type == "RETURN";
    let mut payload = json!({
        "direction": if is_return { "RETURN" } else { "SALE" },
        "goods": goods,
        "payments": [{"type": "CASHLESS_1", "amount_kopecks": total}],
        "totals": if is_return { json!({"sale_kopecks": 0, "return_kopecks": total}) }
                  else { json!({"sale_kopecks": total, "return_kopecks": 0}) },
    });
    if dual {
        payload["dual_tax_mode"] = json!({"tax_group_1": 1, "tax_group_2": 7});
    }
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": "k",
        "cashier_id": null,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    }))
    .unwrap_or_else(|e| panic!("the command parses: {e}"))
}

async fn convert(
    cmd: &CanonicalCommand,
    main: &SqlitePool,
    secure: &SqlitePool,
) -> Result<(), ConvertError> {
    convert_to_signer_payload(cmd, FN, main, secure)
        .await
        .map(|_| ())
}

#[tokio::test]
async fn a_line_in_group_db_is_refused_and_names_the_line() {
    let (_dir, main, secure) = register().await;
    // In the default table ДБ is group 7.
    let cmd = receipt("SELL", &[("Хліб", 1, 0), ("Пальне", 7, 0)], false);

    let err = convert(&cmd, &main, &secure)
        .await
        .expect_err("ДБ is not accepted");

    match err {
        ConvertError::TaxGroupNotAllowed {
            item_name,
            tax_group,
            letter,
        } => {
            assert_eq!(item_name, "Пальне");
            assert_eq!(tax_group, 7);
            assert_eq!(letter, "ДБ");
        }
        other => panic!("got {other:?}"),
    }
}

#[tokio::test]
async fn a_return_in_group_db_is_refused_too() {
    let (_dir, main, secure) = register().await;

    let err = convert(
        &receipt("RETURN", &[("Пальне", 7, 0)], false),
        &main,
        &secure,
    )
    .await
    .expect_err("ДБ is not accepted");

    assert!(
        matches!(err, ConvertError::TaxGroupNotAllowed { tax_group: 7, .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn every_other_group_of_the_default_table_is_still_accepted() {
    let (_dir, main, secure) = register().await;
    // А Б В ГА ГБ ДА Е Ж З К — everything but ДБ, the other excise groups included.
    for group in [1_u8, 2, 3, 4, 5, 6, 8, 9, 10, 11] {
        convert(
            &receipt("SELL", &[("Товар", group, 0)], false),
            &main,
            &secure,
        )
        .await
        .unwrap_or_else(|e| panic!("group {group}: {e:?}"));
    }
}

#[tokio::test]
async fn the_group_is_recognised_by_its_letter_not_by_its_number() {
    let (_dir, main, secure) = register().await;
    // This register keeps ДБ under number 12 as well, and something else is fine anywhere.
    tax_groups::insert(
        &secure,
        &NewTaxGroup {
            fn_id: FN.to_string(),
            tx_num: 12,
            letter: "ДБ".to_string(),
            dtpr: 7.5,
            txpr: 0.0,
            txal: 2,
            txty: 0,
        },
    )
    .await
    .expect_err("one active row per letter: ДБ already exists as group 7");
    // Move the letter: group 7 becomes an ordinary untaxed group, group 12 becomes ДБ.
    sqlx::query("UPDATE tax_groups SET letter = 'Н', dtpr = 0 WHERE fn = ? AND tx_num = 7")
        .bind(FN)
        .execute(&secure)
        .await
        .unwrap();
    tax_groups::insert(
        &secure,
        &NewTaxGroup {
            fn_id: FN.to_string(),
            tx_num: 12,
            letter: "ДБ".to_string(),
            dtpr: 7.5,
            txpr: 0.0,
            txal: 2,
            txty: 0,
        },
    )
    .await
    .expect("ДБ under number 12");

    convert(&receipt("SELL", &[("Товар", 7, 0)], false), &main, &secure)
        .await
        .expect("number 7 is not ДБ on this register");
    let err = convert(
        &receipt("SELL", &[("Пальне", 12, 0)], false),
        &main,
        &secure,
    )
    .await
    .expect_err("ДБ under any number");
    assert!(
        matches!(&err, ConvertError::TaxGroupNotAllowed { tax_group: 12, letter, .. } if letter == "ДБ"),
        "got {err:?}"
    );
}

#[tokio::test]
async fn the_second_tax_group_of_a_line_is_checked_as_well() {
    let (_dir, main, secure) = register().await;

    let err = convert(&receipt("SELL", &[("Пальне", 1, 7)], true), &main, &secure)
        .await
        .expect_err("ДБ as the second group");

    assert!(
        matches!(err, ConvertError::TaxGroupNotAllowed { tax_group: 7, .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_group_the_table_does_not_know_is_left_to_the_signer() {
    // Not this guard's business: it refuses a KNOWN forbidden group, nothing else.
    let (_dir, main, secure) = register().await;

    convert(&receipt("SELL", &[("Товар", 99, 0)], false), &main, &secure)
        .await
        .expect("conversion does not judge an unknown group");
}

#[tokio::test]
async fn the_client_is_told_422_and_nothing_is_left_in_the_inbox() {
    let (_dir, main, secure) = register().await;
    // A register seeded by `bootstrap_fn_defaults` has its payment forms; make sure the card
    // form is there so the refusal can only come from the tax group.
    let _ = pm_insert(
        &secure,
        &NewPaymentMethod {
            fn_id: FN.to_string(),
            pay_index: 2,
            name: "Картка".to_string(),
            iscash: false,
        },
    )
    .await;

    let reply = handle_command(
        &receipt("SELL", &[("Пальне", 7, 0)], false),
        FN,
        DriverId::new("drv-1").unwrap(),
        Protocol::Rest,
        &main,
        &secure,
        &UnimplementedWritePath,
    )
    .await;

    assert_eq!(reply.http_status, 422);
    match reply.body {
        IngressBody::Error(e) => assert_eq!(e.error_code, "TAX_GROUP_NOT_ALLOWED"),
        other => panic!("got {other:?}"),
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox")
        .fetch_one(&main)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}
