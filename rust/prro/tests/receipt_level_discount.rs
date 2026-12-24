//! A discount / markup on the whole receipt is spread over its lines.
//!
//! The ingress payload may carry `payload.discount` — a discount or markup on the receipt as a
//! whole. It never reaches DPS as such. The reference register software has no receipt-level
//! discount on its wire: the point of sale spreads it, and every line carries the difference as
//! its own `<D TR="0">` row. The gateway does the spreading itself and sends the same shape —
//! which also puts the discount where the tax base (per tax group) and the Z report's turnover
//! are computed: on the lines.
//!
//! The rule: each line's share is `amount × charged / Σcharged` (`charged` = the line's sum
//! after its own discount / markup); kopecks lost to rounding down go one each to the lines with
//! the largest remainders, the earlier line first on a tie; a line keeps one adjustment — its own
//! netted with its share.

use prro::db::models::enums::{DocState, DocType, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DocumentId, DriverId, RequestId, ShiftId};
use prro::db::repositories::fiscal_documents as fd;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::node_state;
use prro::db::repositories::payment_methods::{insert as pm_insert, NewPaymentMethod};
use prro::db::repositories::shifts;
use prro::db::repositories::signing_config_snapshots;
use prro::db::types::{DbDocumentId, DbShiftId};
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::ingress::convert::{
    aggregate_z_payload, convert_to_signer_payload, ConvertError, ConvertedPayload,
};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::seam::UnimplementedWritePath;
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
            pay_index: 1,
            name: "Готівка".to_string(),
            iscash: true,
        },
    )
    .await
    .expect("seed cash");
    (dir, main, secure)
}

/// A line of one piece at `price` kopecks in tax group `tax_group`, with an optional own
/// discount / markup.
fn good(price: u64, tax_group: u8, own: Option<(&str, u64)>) -> Value {
    let mut line = json!({"name": "Товар", "quantity_milli": 1000, "price_kopecks": price,
                          "tax_group_1": tax_group, "tax_group_2": 0, "article_code": 42});
    if let Some((direction, amount)) = own {
        line["discount"] =
            json!({"direction": direction, "name": "Своя", "amount_kopecks": amount});
    }
    line
}

/// A receipt of `goods` with a receipt-level discount / markup, paid `paid` in cash.
fn receipt(
    command_type: &str,
    goods: Vec<Value>,
    whole: Option<(&str, u64)>,
    paid: u64,
) -> CanonicalCommand {
    let totals = if command_type == "RETURN" {
        json!({"sale_kopecks": 0, "return_kopecks": paid})
    } else {
        json!({"sale_kopecks": paid, "return_kopecks": 0})
    };
    let mut payload = json!({
        "direction": if command_type == "RETURN" { "RETURN" } else { "SALE" },
        "goods": goods,
        "payments": [{"type": "CASH", "amount_kopecks": paid}],
        "totals": totals,
    });
    if let Some((direction, amount)) = whole {
        payload["discount"] =
            json!({"direction": direction, "name": "На чек", "amount_kopecks": amount});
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
    .expect("the command parses")
}

async fn convert(
    cmd: &CanonicalCommand,
    main: &SqlitePool,
    secure: &SqlitePool,
) -> ConvertedPayload {
    convert_to_signer_payload(cmd, FN, main, secure)
        .await
        .expect("the receipt converts")
}

async fn refused(cmd: &CanonicalCommand, main: &SqlitePool, secure: &SqlitePool) -> ConvertError {
    convert_to_signer_payload(cmd, FN, main, secure)
        .await
        .expect_err("the receipt is refused")
}

/// Each line's adjustment after conversion, as a signed sum: a discount negative, a markup
/// positive, none zero. Fails on a line with more than one adjustment.
fn adjustments_of(converted: &ConvertedPayload) -> Vec<i64> {
    let payload: Value = serde_json::from_str(&converted.payload_json).expect("payload is JSON");
    payload["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(
            |item| match item.get("adjustments").and_then(Value::as_array) {
                None => 0,
                Some(list) if list.is_empty() => 0,
                Some(list) => {
                    assert_eq!(list.len(), 1, "a line keeps ONE adjustment: {item}");
                    assert_eq!(list[0]["mode"], "value");
                    let sum = list[0]["sum"].as_i64().expect("sum");
                    assert!(sum > 0, "{item}");
                    match list[0]["kind"].as_str().expect("kind") {
                        "discount" => -sum,
                        "surcharge" => sum,
                        other => panic!("kind {other}"),
                    }
                }
            },
        )
        .collect()
}

/// The unsigned wire XML of a converted receipt; group 1 is 20% VAT, group 2 is 7% VAT.
fn wire_xml(payload_json: &str, total: i64) -> String {
    let header = DocumentHeader::with_defaults(
        FN.to_string(),
        "12345678".to_string(),
        0,
        "2026-05-28T12:00:00".to_string(),
        String::new(),
    );
    let group = |tx, txpr_bps| ResolvedTaxGroupBps {
        tx,
        txpr_bps,
        dtpr_bps: 0,
        txal: 0,
        txty: 0,
    };
    let taxes = TaxResolutionSnapshot::with_driver_mapping(
        vec![group(1, 2000), group(2, 700)],
        vec![
            DriverNumberMapping {
                driver_number: 1,
                canonical_tx_num: 1,
            },
            DriverNumberMapping {
                driver_number: 2,
                canonical_tx_num: 2,
            },
        ],
    );
    let check = check_payload_from_json_for_testing(header, 7, payload_json, total, Some(&taxes))
        .expect("the signer accepts the converted receipt");
    build_canonical_xml(&CanonicalDoc::Sell(check))
        .expect("xml")
        .into_iter()
        .map(|byte| match byte {
            0x00..=0x7F => char::from(byte),
            0xC0..=0xFF => char::from_u32(0x0410 + u32::from(byte - 0xC0)).expect("А..я"),
            _ => '?',
        })
        .collect()
}

/// Every `<tag …>` row of a wire XML.
fn rows<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    xml.match_indices(&format!("<{tag} "))
        .map(|(start, _)| {
            let end = xml[start..].find('>').expect("the row closes");
            &xml[start..start + end]
        })
        .collect()
}

async fn post(cmd: &CanonicalCommand, main: &SqlitePool, secure: &SqlitePool) -> (u16, String) {
    let reply = handle_command(
        cmd,
        FN,
        DriverId::new("drv-1").unwrap(),
        Protocol::Rest,
        main,
        secure,
        &UnimplementedWritePath,
    )
    .await;
    let code = match reply.body {
        IngressBody::Error(e) => e.error_code,
        other => panic!("expected an error body from the stub write path, got {other:?}"),
    };
    (reply.http_status, code)
}

// ── the spreading ──────────────────────────────────────────────────────────

#[tokio::test]
async fn a_receipt_discount_is_spread_in_proportion_to_what_each_line_is_charged() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "SELL",
        vec![good(10_000, 1, None), good(5_000, 1, None)],
        Some(("DISCOUNT", 1_500)),
        13_500,
    );

    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![-1_000, -500]
    );
}

#[tokio::test]
async fn a_receipt_markup_is_spread_the_same_way_as_surcharges() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "SELL",
        vec![good(10_000, 1, None), good(5_000, 1, None)],
        Some(("MARKUP", 1_500)),
        16_500,
    );

    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![1_000, 500]
    );
}

#[tokio::test]
async fn kopecks_lost_to_rounding_go_to_the_largest_remainders() {
    let (_dir, main, secure) = pools().await;
    // 1.00 over 1.00 / 2.00 / 3.00: exactly 16.67 / 33.33 / 50.00 kopecks. Rounded down that is
    // 16 + 33 + 50 = 99; the kopeck left goes to the line with the largest remainder (.67).
    let cmd = receipt(
        "SELL",
        vec![good(100, 1, None), good(200, 1, None), good(300, 1, None)],
        Some(("DISCOUNT", 100)),
        500,
    );
    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![-17, -33, -50]
    );

    // The other way round the remainder is the second line's (.67 again, now at index 1).
    let cmd = receipt(
        "SELL",
        vec![good(200, 1, None), good(100, 1, None), good(300, 1, None)],
        Some(("DISCOUNT", 100)),
        500,
    );
    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![-33, -17, -50]
    );
}

#[tokio::test]
async fn on_equal_remainders_the_earlier_line_takes_the_kopeck() {
    let (_dir, main, secure) = pools().await;
    // 0.02 over three equal lines: 0.67 of a kopeck each; two kopecks to hand out.
    let cmd = receipt(
        "SELL",
        vec![good(100, 1, None), good(100, 1, None), good(100, 1, None)],
        Some(("DISCOUNT", 2)),
        298,
    );

    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![-1, -1, 0]
    );
}

#[tokio::test]
async fn the_shares_always_add_up_to_the_discount_and_stay_within_a_kopeck_of_exact() {
    let (_dir, main, secure) = pools().await;
    let prices = [333_u64, 1, 667, 250];
    let total: u64 = prices.iter().sum();
    for amount in 1..total {
        let cmd = receipt(
            "SELL",
            prices.iter().map(|p| good(*p, 1, None)).collect(),
            Some(("DISCOUNT", amount)),
            total - amount,
        );
        let shares = adjustments_of(&convert(&cmd, &main, &secure).await);

        assert_eq!(
            -shares.iter().sum::<i64>(),
            amount as i64,
            "amount {amount}"
        );
        for (share, price) in shares.iter().zip(prices) {
            let share = -share;
            assert!(
                share >= 0 && share <= price as i64,
                "amount {amount}: {shares:?}"
            );
            // |share − amount × price / total| < 1 kopeck, in whole numbers.
            let exact_times_total = (amount * price) as i64;
            let off = (share * total as i64 - exact_times_total).abs();
            assert!(off < total as i64, "amount {amount}: {shares:?}");
        }
    }
}

#[tokio::test]
async fn the_proportion_is_what_a_line_is_charged_after_its_own_discount() {
    let (_dir, main, secure) = pools().await;
    // 100.00 with its own discount of 50.00 is charged 50.00 — as much as the second line.
    let cmd = receipt(
        "SELL",
        vec![
            good(10_000, 1, Some(("DISCOUNT", 5_000))),
            good(5_000, 1, None),
        ],
        Some(("DISCOUNT", 1_000)),
        9_000,
    );

    // The first line's own 50.00 and its share of 5.00 are ONE discount of 55.00.
    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![-5_500, -500]
    );
}

#[tokio::test]
async fn a_lines_own_markup_and_its_share_of_a_discount_are_netted() {
    let (_dir, main, secure) = pools().await;
    // One line: own markup, then a receipt discount smaller than / equal to / larger than it.
    for (own_markup, whole_discount, left) in
        [(500_u64, 300_u64, 200_i64), (500, 500, 0), (500, 800, -300)]
    {
        let paid = 10_000 + own_markup - whole_discount;
        let cmd = receipt(
            "SELL",
            vec![good(10_000, 1, Some(("MARKUP", own_markup)))],
            Some(("DISCOUNT", whole_discount)),
            paid,
        );

        assert_eq!(
            adjustments_of(&convert(&cmd, &main, &secure).await),
            vec![left],
            "markup {own_markup}, discount {whole_discount}"
        );
    }
}

#[tokio::test]
async fn a_lines_own_discount_and_its_share_of_a_markup_are_netted() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "SELL",
        vec![good(10_000, 1, Some(("DISCOUNT", 500)))],
        Some(("MARKUP", 800)),
        10_300,
    );

    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![300]
    );
}

#[tokio::test]
async fn a_line_whose_share_is_nothing_keeps_what_it_had() {
    let (_dir, main, secure) = pools().await;
    // 0.01 over 100.00 and 0.01: the whole kopeck goes to the first line.
    let cmd = receipt(
        "SELL",
        vec![
            good(10_000, 1, None),
            good(1, 1, None),
            good(300, 1, Some(("MARKUP", 7))),
        ],
        Some(("DISCOUNT", 1)),
        10_307,
    );

    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![-1, 0, 7]
    );
}

#[tokio::test]
async fn a_line_discounted_to_exactly_nothing_takes_no_share_and_does_not_stop_the_rest() {
    let (_dir, main, secure) = pools().await;
    // The second line is given away (its own discount is its whole sum): it is charged nothing,
    // so the receipt's discount falls on the first line alone.
    let cmd = receipt(
        "SELL",
        vec![
            good(10_000, 1, None),
            good(1_000, 1, Some(("DISCOUNT", 1_000))),
        ],
        Some(("DISCOUNT", 100)),
        9_900,
    );

    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![-100, -1_000]
    );
}

#[tokio::test]
async fn a_return_is_spread_the_same_way() {
    let (_dir, main, secure) = pools().await;
    let mut cmd = receipt(
        "RETURN",
        vec![good(10_000, 1, None), good(5_000, 1, None)],
        Some(("DISCOUNT", 1_500)),
        13_500,
    );
    // Paid back without cash, so the drawer's balance is not this test's subject.
    cmd.payload.payments.clear();

    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![-1_000, -500]
    );
}

// ── what is the same receipt, and what is refused ──────────────────────────

#[tokio::test]
async fn a_zero_receipt_discount_is_the_receipt_without_one() {
    let (_dir, main, secure) = pools().await;
    let goods = || {
        vec![
            good(10_000, 1, Some(("DISCOUNT", 100))),
            good(5_000, 1, None),
        ]
    };
    let without = convert(&receipt("SELL", goods(), None, 14_900), &main, &secure).await;
    let with_zero = convert(
        &receipt("SELL", goods(), Some(("DISCOUNT", 0)), 14_900),
        &main,
        &secure,
    )
    .await;

    assert_eq!(with_zero.payload_json, without.payload_json);
    assert_eq!(
        with_zero.payload_sha256_canonical,
        without.payload_sha256_canonical
    );
}

#[tokio::test]
async fn a_zero_amount_is_not_judged_at_all() {
    // A receipt a real discount could not be spread over (a line discounted below nothing) is
    // the same receipt with a zero one — in either direction — as without.
    let (_dir, main, secure) = pools().await;
    let goods = || {
        vec![
            good(10_000, 1, None),
            good(1_000, 1, Some(("DISCOUNT", 1_500))),
        ]
    };
    let without = convert(&receipt("SELL", goods(), None, 9_500), &main, &secure).await;
    for direction in ["DISCOUNT", "MARKUP"] {
        let with_zero = convert(
            &receipt("SELL", goods(), Some((direction, 0)), 9_500),
            &main,
            &secure,
        )
        .await;
        assert_eq!(with_zero.payload_json, without.payload_json, "{direction}");
    }
}

#[tokio::test]
async fn a_receipt_with_and_without_the_discount_are_different_documents() {
    let (_dir, main, secure) = pools().await;
    let goods = || vec![good(10_000, 1, None)];
    let without = convert(&receipt("SELL", goods(), None, 10_000), &main, &secure).await;
    // Declared and paid what is owed after the discount (the declared total must be that).
    let with = convert(
        &receipt("SELL", goods(), Some(("DISCOUNT", 1)), 9_999),
        &main,
        &secure,
    )
    .await;

    assert_ne!(
        with.payload_sha256_canonical,
        without.payload_sha256_canonical
    );
}

#[tokio::test]
async fn a_discount_must_leave_something_to_pay() {
    let (_dir, main, secure) = pools().await;
    for amount in [15_000_u64, 15_001, 99_999] {
        let cmd = receipt(
            "SELL",
            vec![good(10_000, 1, None), good(5_000, 1, None)],
            Some(("DISCOUNT", amount)),
            1,
        );
        match refused(&cmd, &main, &secure).await {
            ConvertError::ReceiptAdjustmentRefused {
                amount_kop,
                goods_kop,
            } => {
                assert_eq!((amount_kop, goods_kop), (amount as i64, 15_000))
            }
            other => panic!("{amount}: got {other:?}"),
        }
    }
    // One kopeck less than everything is still a receipt.
    let cmd = receipt(
        "SELL",
        vec![good(10_000, 1, None), good(5_000, 1, None)],
        Some(("DISCOUNT", 14_999)),
        1,
    );
    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await)
            .iter()
            .sum::<i64>(),
        -14_999
    );
}

#[tokio::test]
async fn the_limit_is_what_the_lines_are_charged_not_their_list_price() {
    let (_dir, main, secure) = pools().await;
    // 100.00 with its own discount of 40.00: 60.00 is charged.
    let cmd = receipt(
        "SELL",
        vec![good(10_000, 1, Some(("DISCOUNT", 4_000)))],
        Some(("DISCOUNT", 6_000)),
        1,
    );

    match refused(&cmd, &main, &secure).await {
        ConvertError::ReceiptAdjustmentRefused {
            amount_kop,
            goods_kop,
        } => {
            assert_eq!((amount_kop, goods_kop), (6_000, 6_000))
        }
        other => panic!("got {other:?}"),
    }
}

#[tokio::test]
async fn a_markup_needs_something_to_be_spread_over() {
    let (_dir, main, secure) = pools().await;
    // The only line is discounted to nothing.
    let cmd = receipt(
        "SELL",
        vec![good(10_000, 1, Some(("DISCOUNT", 10_000)))],
        Some(("MARKUP", 500)),
        500,
    );

    match refused(&cmd, &main, &secure).await {
        ConvertError::ReceiptAdjustmentRefused {
            amount_kop,
            goods_kop,
        } => {
            assert_eq!((amount_kop, goods_kop), (500, 0))
        }
        other => panic!("got {other:?}"),
    }
    // A markup larger than the goods is fine — there is no upper limit to it.
    let cmd = receipt("SELL", vec![good(100, 1, None)], Some(("MARKUP", 500)), 600);
    assert_eq!(
        adjustments_of(&convert(&cmd, &main, &secure).await),
        vec![500]
    );
}

#[tokio::test]
async fn a_line_discounted_below_nothing_makes_the_receipt_discount_unspreadable() {
    let (_dir, main, secure) = pools().await;
    // The second line's own discount exceeds its sum: there is no proportion to take from it.
    let cmd = receipt(
        "SELL",
        vec![
            good(10_000, 1, None),
            good(1_000, 1, Some(("DISCOUNT", 1_500))),
        ],
        Some(("DISCOUNT", 100)),
        9_400,
    );

    assert!(matches!(
        refused(&cmd, &main, &secure).await,
        ConvertError::ReceiptAdjustmentRefused { .. }
    ));
    // The same with a markup on the receipt.
    let cmd = receipt(
        "SELL",
        vec![
            good(10_000, 1, None),
            good(1_000, 1, Some(("DISCOUNT", 1_500))),
        ],
        Some(("MARKUP", 100)),
        9_600,
    );
    assert!(matches!(
        refused(&cmd, &main, &secure).await,
        ConvertError::ReceiptAdjustmentRefused { .. }
    ));
}

#[tokio::test]
async fn a_receipt_discount_on_a_document_that_is_not_a_receipt_is_refused() {
    let (_dir, main, secure) = pools().await;
    let mut cmd = receipt(
        "SELL",
        vec![good(10_000, 1, None)],
        Some(("DISCOUNT", 100)),
        9_900,
    );
    cmd.command_type = serde_json::from_value(json!("SHIFT_OPEN")).unwrap();
    cmd.payload.goods.clear();
    cmd.payload.payments.clear();

    assert!(matches!(
        refused(&cmd, &main, &secure).await,
        ConvertError::ReceiptAdjustmentNotSupported
    ));
}

// ── what is owed ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_sale_is_paid_when_the_goods_less_the_receipt_discount_are_paid() {
    let (_dir, main, secure) = pools().await;
    let goods = || vec![good(10_000, 1, None), good(5_000, 1, None)];

    convert(
        &receipt("SELL", goods(), Some(("DISCOUNT", 1_500)), 13_500),
        &main,
        &secure,
    )
    .await;
    // Declared at what is owed (13 500), paid a kopeck less: the underpayment.
    let mut short = receipt("SELL", goods(), Some(("DISCOUNT", 1_500)), 13_499);
    short.payload.totals.sale_kopecks = 13_500;
    match refused(&short, &main, &secure).await {
        ConvertError::UnderpaymentRefused {
            goods_kop,
            paid_kop,
            ..
        } => {
            assert_eq!((goods_kop, paid_kop), (13_500, 13_499))
        }
        other => panic!("got {other:?}"),
    }
    // A markup raises what is owed.
    let mut short = receipt("SELL", goods(), Some(("MARKUP", 1_500)), 16_499);
    short.payload.totals.sale_kopecks = 16_500;
    match refused(&short, &main, &secure).await {
        ConvertError::UnderpaymentRefused {
            goods_kop,
            paid_kop,
            ..
        } => {
            assert_eq!((goods_kop, paid_kop), (16_500, 16_499))
        }
        other => panic!("got {other:?}"),
    }
}

// ── the wire and the tax ───────────────────────────────────────────────────

#[tokio::test]
async fn the_wire_carries_a_discount_row_per_line_and_none_for_the_receipt() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "SELL",
        vec![good(10_000, 1, None), good(5_000, 1, None)],
        Some(("DISCOUNT", 1_500)),
        13_500,
    );

    let xml = wire_xml(&convert(&cmd, &main, &secure).await.payload_json, 13_500);

    // The lines keep their list price …
    let lines = rows(&xml, "P");
    assert!(lines[0].contains("SM=\"10000\""), "{xml}");
    assert!(lines[1].contains("SM=\"5000\""), "{xml}");
    // … each with its own discount row (`TR="0"` — a line's discount) …
    let discounts = rows(&xml, "D");
    assert_eq!(discounts.len(), 2, "{xml}");
    assert!(
        discounts[0].contains("SM=\"1000\"") && discounts[0].contains("TR=\"0\""),
        "{xml}"
    );
    assert!(
        discounts[1].contains("SM=\"500\"") && discounts[1].contains("TR=\"0\""),
        "{xml}"
    );
    // … and nothing on the receipt as a whole.
    assert!(!xml.contains("TR=\"1\""), "{xml}");
}

#[tokio::test]
async fn the_tax_of_each_group_is_the_tax_of_what_its_lines_are_charged() {
    let (_dir, main, secure) = pools().await;
    // 100.00 at 20% and 107.00 at 7%; 20.70 off the receipt is 10.00 and 10.70 off the lines.
    let cmd = receipt(
        "SELL",
        vec![good(10_000, 1, None), good(10_700, 2, None)],
        Some(("DISCOUNT", 2_070)),
        18_630,
    );
    let converted = convert(&cmd, &main, &secure).await;
    assert_eq!(adjustments_of(&converted), vec![-1_000, -1_070]);

    let xml = wire_xml(&converted.payload_json, 18_630);

    let taxes = rows(&xml, "TX");
    assert_eq!(taxes.len(), 2, "{xml}");
    let of = |rate: &str| {
        *taxes
            .iter()
            .find(|row| row.contains(&format!("TXPR=\"{rate}\"")))
            .unwrap_or_else(|| panic!("no {rate} row in {xml}"))
    };
    // 90.00 × 20/120 = 15.00; 96.30 × 7/107 = 6.30.
    assert!(of("20.00").contains("TXSM=\"1500\""), "{xml}");
    assert!(of("7.00").contains("TXSM=\"630\""), "{xml}");
}

// ── at the ingress boundary ────────────────────────────────────────────────

#[tokio::test]
async fn ingress_lets_a_receipt_discount_through_and_refuses_an_impossible_one_as_422() {
    let (_dir, main, secure) = pools().await;
    let goods = || vec![good(10_000, 1, None)];

    // Reaches the write path (the stub answers 501) instead of being refused at conversion.
    assert_eq!(
        post(
            &receipt("SELL", goods(), Some(("DISCOUNT", 1_000)), 9_000),
            &main,
            &secure
        )
        .await,
        (501, "NOT_IMPLEMENTED".to_owned())
    );
    assert_eq!(
        post(
            &receipt("SELL", goods(), Some(("DISCOUNT", 10_000)), 1),
            &main,
            &secure
        )
        .await,
        (422, "RECEIPT_DISCOUNT_REFUSED".to_owned())
    );
    let mut not_a_receipt = receipt("SELL", goods(), Some(("DISCOUNT", 100)), 9_900);
    not_a_receipt.command_type = serde_json::from_value(json!("SHIFT_OPEN")).unwrap();
    not_a_receipt.payload.goods.clear();
    not_a_receipt.payload.payments.clear();
    assert_eq!(
        post(&not_a_receipt, &main, &secure).await,
        (422, "RECEIPT_DISCOUNT_NOT_SUPPORTED".to_owned())
    );
    // A refused receipt leaves nothing behind.
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox")
        .fetch_one(&main)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn a_receipt_without_the_discount_serializes_as_before() {
    let cmd = receipt("SELL", vec![good(10_000, 1, None)], None, 10_000);
    let again = serde_json::to_value(&cmd).unwrap();
    assert!(again["payload"].get("discount").is_none(), "{again}");

    let with = receipt(
        "SELL",
        vec![good(10_000, 1, None)],
        Some(("DISCOUNT", 100)),
        9_900,
    );
    assert_eq!(
        serde_json::to_value(&with).unwrap()["payload"]["discount"],
        json!({"direction": "DISCOUNT", "name": "На чек", "amount_kopecks": 100})
    );
}

// ── the Z report ───────────────────────────────────────────────────────────

async fn open_shift(main: &SqlitePool) -> (ShiftId, i64) {
    fn_repo::insert(
        main,
        &NewFnConfig {
            fiscal_number: FN.to_string(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("seed fn_config");
    let snapshot = TaxResolutionSnapshot::new(vec![ResolvedTaxGroupBps {
        tx: 1,
        txpr_bps: 2000,
        dtpr_bps: 0,
        txal: 0,
        txty: 0,
    }]);
    let snapshot_id = signing_config_snapshots::insert_or_get_id(main, FN, "driver-1", &snapshot)
        .await
        .expect("seed tax snapshot");
    let shift = ShiftId::new();
    shifts::insert_created(main, shift, FN, "ONLINE", "cashier-1", 0)
        .await
        .expect("seed shift");
    node_state::upsert_initial(main, FN, NodeMode::Online, ShiftState::Opened, 1)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET current_shift_id = ? WHERE fiscal_number = ?")
        .bind(DbShiftId(shift))
        .bind(FN)
        .execute(main)
        .await
        .unwrap();
    (shift, snapshot_id)
}

/// An issued (ACK) receipt of the shift with the given stored payload.
async fn issued(
    main: &SqlitePool,
    shift: ShiftId,
    snapshot_id: i64,
    lnd: i64,
    doc_type: DocType,
    payload_json: String,
) {
    let new = fd::NewDocument {
        document_id: DocumentId::new(),
        request_id: RequestId::new(),
        fiscal_number: FN.to_string(),
        shift_id: Some(shift),
        offline_session_id: None,
        lnd,
        doc_type,
        backend_profile_id: "b".into(),
        transport_profile_id: "t".into(),
        fs_mode: "ONLINE",
        business_ts: "2026-06-05T12:00:00Z".into(),
        total_sum_kop: Some(0),
        payload_json,
        payload_sha256_canonical: [0u8; 32],
        source_sha256: [0u8; 32],
        unsigned_xml_sha256: None,
        previous_hash: None,
        signed_by_cashier_id: None,
        signing_config_snapshot_id: Some(snapshot_id),
    };
    let id = new.document_id;
    fd::insert_prepared(main, &new).await.expect("insert");
    sqlx::query("UPDATE fiscal_documents SET state = ? WHERE document_id = ?")
        .bind(DocState::Ack.as_str())
        .bind(DbDocumentId(id))
        .execute(main)
        .await
        .expect("set state");
}

async fn z_tax_row(main: &SqlitePool) -> Value {
    let z: Value =
        serde_json::from_str(&aggregate_z_payload(main, FN).await.expect("z").payload_json)
            .unwrap();
    z["tax_summaries"]
        .as_array()
        .expect("tax_summaries")
        .iter()
        .find(|row| row["tx"] == 1)
        .unwrap_or_else(|| panic!("no group 1 in {z}"))
        .clone()
}

#[tokio::test]
async fn the_z_reports_turnover_and_tax_are_those_of_the_money_charged() {
    let (_dir, main, secure) = pools().await;
    let (shift, snapshot_id) = open_shift(&main).await;
    let sale = convert(
        &receipt(
            "SELL",
            vec![good(10_000, 1, None), good(5_000, 1, None)],
            Some(("DISCOUNT", 1_500)),
            13_500,
        ),
        &main,
        &secure,
    )
    .await
    .payload_json;
    issued(&main, shift, snapshot_id, 1, DocType::Sell, sale).await;

    let row = z_tax_row(&main).await;

    // 150.00 less 15.00 = 135.00; VAT 135.00 × 20/120 = 22.50.
    assert_eq!(row["smi"], 13_500, "{row}");
    assert_eq!(row["txi"], 2_250, "{row}");
}
