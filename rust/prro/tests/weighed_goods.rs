//! Weighed goods: a line whose `price × quantity` is not a whole number of kopecks.
//!
//! 0.357 kg at 45.90 is 16.3863. Such a line used to be refused (`SUM_NOT_DIVISIBLE`, "typed
//! error until a rounding policy is agreed"). The policy: the line's full price is the product
//! rounded HALF-UP to the kopeck — what a point of sale charges for it. The quantity and the
//! price travel as they are; only the sum is rounded.

use prro::db::repositories::payment_methods::{insert as pm_insert, NewPaymentMethod};
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::ingress::convert::{convert_to_signer_payload, ConvertError};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::services::write_path::stage_sign::check_payload_from_json_for_testing;
use prro::services::write_path::tax_summary::{
    DriverNumberMapping, ResolvedTaxGroupBps, TaxResolutionSnapshot,
};
use prro::xml::{build_canonical_xml, CanonicalDoc, DocumentHeader};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

async fn pools() -> (tempfile::TempDir, SqlitePool, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open main");
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open secure");
    pm_insert(
        &secure,
        &NewPaymentMethod {
            fn_id: FN.to_string(),
            pay_index: 2,
            name: "Картка".to_string(),
            iscash: false,
        },
    )
    .await
    .expect("seed card");
    (dir, main, secure)
}

/// A sale of one line (tax group 1), paid `paid` kopecks by card, with an optional discount.
fn sale(price_kopecks: u64, quantity_milli: u64, discount: Value, paid: u64) -> CanonicalCommand {
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": "SELL",
        "idempotency_key": "k",
        "cashier_id": null,
        "department": null,
        "return_check_number": null,
        "payload": {
            "direction": "SALE",
            "goods": [{"name": "Сир", "quantity_milli": quantity_milli, "price_kopecks": price_kopecks,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 42, "discount": discount}],
            "payments": [{"type": "CASHLESS_1", "amount_kopecks": paid}],
            "totals": {"sale_kopecks": paid, "return_kopecks": 0},
        }
    }))
    .expect("the command parses")
}

async fn line_of(
    cmd: &CanonicalCommand,
    main: &SqlitePool,
    secure: &SqlitePool,
) -> Result<Value, ConvertError> {
    let converted = convert_to_signer_payload(cmd, FN, main, secure).await?;
    let payload: Value = serde_json::from_str(&converted.payload_json).expect("json");
    Ok(payload["items"][0].clone())
}

#[tokio::test]
async fn the_full_price_of_a_line_is_the_product_rounded_half_up_to_the_kopeck() {
    let (_dir, main, secure) = pools().await;
    for (price, quantity, sum) in [
        (4_590_u64, 357_u64, 1_639_i64), // 16.3863
        (8_990, 345, 3_102),             // 31.0155
        (8_990, 344, 3_093),             // 30.9256
        (4_590, 356, 1_634),             // 16.3404: below half stays down
        (333, 1_001, 333),               // 333.333
        (999, 1_500, 1_499),             // 1498.5: exactly half rounds up
        (1_001, 1_500, 1_502),           // 1501.5: and so does the next one (not to even)
        (1, 500, 1),                     // 0.5
        (1_000, 1_499, 1_499),           // 1499.0 — a whole product is untouched
        (15_000, 2_000, 30_000),
    ] {
        let line = line_of(
            &sale(price, quantity, Value::Null, sum as u64),
            &main,
            &secure,
        )
        .await
        .unwrap_or_else(|e| panic!("{price} × {quantity}: {e:?}"));
        assert_eq!(line["sum_kop"], sum, "{price} × {quantity}");
        // The quantity and the price are carried as given.
        assert_eq!(line["price_kop"], price);
        assert_eq!(line["quantity_thousandths"], quantity);
    }
}

#[tokio::test]
async fn a_line_that_rounds_to_nothing_is_still_not_a_fiscal_line() {
    let (_dir, main, secure) = pools().await;
    for (price, quantity) in [(1_u64, 499_u64), (100, 1), (4, 100)] {
        let err = line_of(&sale(price, quantity, Value::Null, 1), &main, &secure)
            .await
            .expect_err("a zero line");
        assert!(
            matches!(err, ConvertError::ZeroPriceLine { .. }),
            "{price} × {quantity}: {err:?}"
        );
    }
}

#[tokio::test]
async fn a_weighed_line_is_paid_at_its_rounded_price_and_not_a_kopeck_less() {
    let (_dir, main, secure) = pools().await;

    line_of(&sale(4_590, 357, Value::Null, 1_639), &main, &secure)
        .await
        .expect("paid in full");

    // Declared at the rounded price (a declared total must be what is owed), paid a kopeck less.
    let mut short = sale(4_590, 357, Value::Null, 1_638);
    short.payload.totals.sale_kopecks = 1_639;
    let err = line_of(&short, &main, &secure)
        .await
        .expect_err("one kopeck short");
    assert!(
        matches!(
            err,
            ConvertError::UnderpaymentRefused {
                goods_kop: 1_639,
                owed_kop: 1_639,
                paid_kop: 1_638
            }
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_weighed_line_with_a_discount_is_paid_at_the_rounded_price_less_the_discount() {
    let (_dir, main, secure) = pools().await;
    // 16.39 full, charged 15.00: the caller states the 1.39.
    let discount = json!({"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 139});

    let line = line_of(&sale(4_590, 357, discount, 1_500), &main, &secure)
        .await
        .expect("paid at the discounted price");

    assert_eq!(line["sum_kop"], 1_639);
    assert_eq!(line["adjustments"][0]["sum"], 139);
}

#[tokio::test]
async fn the_wire_line_carries_the_quantity_the_price_and_the_rounded_sum_and_tax_is_on_that_sum() {
    let (_dir, main, secure) = pools().await;
    let converted =
        convert_to_signer_payload(&sale(4_590, 357, Value::Null, 1_639), FN, &main, &secure)
            .await
            .expect("converts");
    let header = DocumentHeader::with_defaults(
        FN.to_string(),
        "12345678".to_string(),
        0,
        "2026-05-28T12:00:00".to_string(),
        String::new(),
    );
    let taxes = TaxResolutionSnapshot::with_driver_mapping(
        vec![ResolvedTaxGroupBps {
            tx: 1,
            txpr_bps: 2000,
            dtpr_bps: 0,
            txal: 0,
            txty: 0,
        }],
        vec![DriverNumberMapping {
            driver_number: 1,
            canonical_tx_num: 1,
        }],
    );
    let check = check_payload_from_json_for_testing(
        header,
        7,
        &converted.payload_json,
        1_639,
        Some(&taxes),
    )
    .expect("the signer accepts it");
    let xml: String = build_canonical_xml(&CanonicalDoc::Sell(check))
        .expect("xml")
        .into_iter()
        .map(|byte| if byte < 0x80 { char::from(byte) } else { '?' })
        .collect();

    let row = |tag: &str| {
        let start = xml
            .find(&format!("<{tag} "))
            .unwrap_or_else(|| panic!("no <{tag}> in {xml}"));
        let end = xml[start..].find('>').expect("closes");
        xml[start..start + end].to_owned()
    };
    let line = row("P");
    for attribute in ["PRC=\"4590\"", "Q=\"357\"", "SM=\"1639\""] {
        assert!(line.contains(attribute), "{attribute} missing from {line}");
    }
    // 16.39 × 20/120 = 2.7317 → 2.73.
    assert!(row("TX").contains("TXSM=\"273\""), "{}", row("TX"));
}
