//! Migration 054, second setting — the checks of excise stamps (`FiscalLine::excise_stamps`) at
//! the ingress (operator rulings 2026-12-16).
//!
//! A stamp is scanned once (in a restaurant when the first portion is poured from the bottle;
//! later portions go without one). So:
//! - on EVERY register, every line that carries stamps (a sale or a return, whatever its tax
//!   group): a stamp is exactly 4 Latin capitals and 6 digits as given (`EXCISE_STAMP_INVALID`),
//!   and a stamp is given once per receipt — not twice in a line, not in two lines
//!   (`EXCISE_STAMP_REPEATED`);
//! - on a register that sells by whole bottles only (the strict setting, default off — a SHOP
//!   selling by the PIECE: the quantity is bottles): a line with stamps has a whole quantity and as
//!   many stamps as units (`EXCISE_STAMP_COUNT_MISMATCH`). A venue selling by VOLUME (a restaurant:
//!   the quantity is litres) leaves it off — the number of bottles cannot be told from the quantity;
//! - whether a line needs a stamp at all is not judged;
//! - the order on one receipt: forbidden group → sale not allowed → УКТ ЗЕД → stamp invalid →
//!   stamp repeated → count mismatch; every refusal before anything is minted, audited;
//! - the cash console obeys the same rule (it no longer counts stamps itself);
//! - the setting is written by the command and the page, each keeping the other setting.
//!
//! Over the console stand (the one production write path, real migrated databases, the default
//! tax table, a stub tax service that accepts everything — nothing contacts a real server).

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::admin_w4_z0::{run_set_excise_sale, set_excise_sale_by, CfgAdminError};
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::db::repositories::excise_sale_settings::{self, ExciseSaleSettings};
use prro::runtime::ingress::server::{router, IngressState};
use serde_json::{json, Value};
use tower::ServiceExt;

const STAMP_EVENT: &str = "INGRESS_EXCISE_STAMP_REFUSED";
const SETTING_EVENT: &str = "ADMIN_FN_EXCISE_SALE_SET";
const CODE: &str = "2208208400";
/// Well-formed excise stamps: 4 Latin capitals and 6 digits (the paper stamp's series and number).
const S1: &str = "ABCD000001";
const S2: &str = "ABCD000002";
const S3: &str = "ABCD000003";
const S4: &str = "ABCD000004";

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

async fn post_raw(r: &Router, cmd: &Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/ingress/webcheck")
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

async fn post_ok(r: &Router, cmd: &Value) -> Value {
    let (status, v) = post_raw(r, cmd).await;
    assert_eq!(status, StatusCode::OK, "expected accepted: {cmd} -> {v}");
    assert_eq!(v["ok"], true, "{v}");
    v
}

/// The refusal's code, asserted 422.
async fn refused(r: &Router, cmd: &Value) -> String {
    let (status, v) = post_raw(r, cmd).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "expected refused: {cmd} -> {v}"
    );
    v["error_code"].as_str().expect("error_code").to_string()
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

/// A line at 100.00 per unit in group 1 (`А`, no excise) — stamps are checked whatever the group.
fn line(name: &str, quantity_milli: u64, stamps: &[&str]) -> Value {
    json!({"name": name, "quantity_milli": quantity_milli, "price_kopecks": 10000,
           "tax_group_1": 1, "tax_group_2": 0, "article_code": 7, "excise_stamps": stamps})
}

/// [`line`] in `group` with a УКТ ЗЕД code.
fn coded(name: &str, group: u8, quantity_milli: u64, stamps: &[&str]) -> Value {
    let mut l = line(name, quantity_milli, stamps);
    l["tax_group_1"] = json!(group);
    l["uktzed"] = json!(CODE);
    l
}

fn total(lines: &[Value]) -> u64 {
    lines
        .iter()
        .map(|l| l["quantity_milli"].as_u64().unwrap() * 10000 / 1000)
        .sum()
}

/// A sale of `lines`, paid in cash.
fn sale(idem: &str, lines: Vec<Value>) -> Value {
    let total = total(&lines);
    command(
        "SELL",
        idem,
        json!({
            "direction": "SALE",
            "goods": lines,
            "payments": [{"type": "CASH", "amount_kopecks": total}],
            "totals": {"sale_kopecks": total, "return_kopecks": 0},
        }),
    )
}

/// A return of `lines`, paid back by card.
fn take_back(idem: &str, lines: Vec<Value>) -> Value {
    let total = total(&lines);
    command(
        "RETURN",
        idem,
        json!({
            "direction": "RETURN",
            "goods": lines,
            "payments": [{"type": "CASHLESS_1", "amount_kopecks": total}],
            "totals": {"sale_kopecks": 0, "return_kopecks": total},
        }),
    )
}

async fn open_shift(r: &Router) {
    post_ok(
        r,
        &command(
            "SHIFT_OPEN",
            "open-1",
            json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}}),
        ),
    )
    .await;
}

async fn set(s: &Stand, allowed: Option<bool>, whole_units_only: Option<bool>) {
    set_excise_sale_by(s.db(), FN, allowed, whole_units_only, None)
        .await
        .expect("the settings");
}

async fn scalar(s: &Stand, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(s.db())
        .await
        .unwrap()
}

/// `(documents, inbox rows, next local number)` of the register.
async fn ledger(s: &Stand) -> (i64, i64, i64) {
    (
        scalar(
            s,
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
        )
        .await,
        scalar(
            s,
            "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ?",
        )
        .await,
        scalar(s, "SELECT next_lnd FROM node_state WHERE fiscal_number = ?").await,
    )
}

async fn stamp_refusals(s: &Stand) -> Vec<Value> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = ? AND entity_id = ? \
         ORDER BY audit_id",
    )
    .bind(STAMP_EVENT)
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap();
    rows.iter()
        .map(|p| serde_json::from_str(p).unwrap())
        .collect()
}

async fn assert_clean(s: &Stand) {
    let v = prro::db::invariant_scan::scan(s.db()).await.unwrap();
    assert!(v.is_empty(), "invariant_scan is clean: {v:#?}");
}

// ── the rule in both modes ──────────────────────────────────────────────────

/// 0.050 of a bottle with its one stamp: a portion — accepted by default; on a register that
/// sells by whole bottles only (a shop selling by the piece), refused before anything is minted,
/// and audited.
#[tokio::test]
async fn a_fractional_quantity_with_one_stamp_is_a_portion_unless_by_whole_bottles() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    post_ok(&r, &sale("pour-1", vec![line("Віскі 50 мл", 50, &[S1])])).await;

    set(&s, None, Some(true)).await;
    let before = ledger(&s).await;
    assert_eq!(
        refused(&r, &sale("pour-2", vec![line("Віскі 50 мл", 50, &[S1])])).await,
        "EXCISE_STAMP_COUNT_MISMATCH"
    );
    assert_eq!(ledger(&s).await, before, "nothing minted, no lnd consumed");
    let rows = stamp_refusals(&s).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["code"], "EXCISE_STAMP_COUNT_MISMATCH");
    assert_eq!(rows[0]["command_type"], "SELL");
    assert_eq!(rows[0]["item_name"], "Віскі 50 мл");
    assert_eq!(rows[0]["quantity_milli"], 50);
    assert_eq!(rows[0]["stamps"], 1);
    assert_eq!(
        prro::admin_ui::glossary::audit_event(STAMP_EVENT),
        Some(
            "документ не видано: акцизна марка не з 4 латинських літер і 6 цифр, повторюється \
             або марок не стільки, скільки пляшок"
        )
    );
    assert_clean(&s).await;
}

/// A cocktail — one unit, two stamps: accepted by default, refused by whole bottles only.
#[tokio::test]
async fn a_cocktail_of_one_unit_with_two_stamps_unless_by_whole_bottles() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    post_ok(
        &r,
        &sale("cocktail-1", vec![line("Коктейль", 1000, &[S1, S2])]),
    )
    .await;
    set(&s, None, Some(true)).await;
    assert_eq!(
        refused(
            &r,
            &sale("cocktail-2", vec![line("Коктейль", 1000, &[S1, S2])])
        )
        .await,
        "EXCISE_STAMP_COUNT_MISMATCH"
    );
    // Sold by the piece (a shop): two bottles with their two stamps are fine, with one not.
    post_ok(
        &r,
        &sale("bottles-1", vec![line("Горілка", 2000, &[S3, S4])]),
    )
    .await;
    assert_eq!(
        refused(&r, &sale("bottles-2", vec![line("Горілка", 2000, &[S3])])).await,
        "EXCISE_STAMP_COUNT_MISMATCH"
    );
}

/// The same stamp in two lines of a receipt is refused in BOTH modes (operator ruling 2026-12-16:
/// a stamp is scanned once — with the first portion poured from the bottle; later portions go
/// without one, and such a line is accepted). The test's name predates that ruling.
#[tokio::test]
async fn the_same_stamp_in_two_lines_repeats_only_by_whole_bottles() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    let two_portions = |idem: &str| {
        sale(
            idem,
            vec![
                line("Віскі 50 мл", 50, &[S1]),
                line("Віскі 100 мл", 100, &[S1]),
            ],
        )
    };
    assert_eq!(
        refused(&r, &two_portions("pour-1")).await,
        "EXCISE_STAMP_REPEATED"
    );
    // The first portion with the stamp, the next without: accepted.
    post_ok(
        &r,
        &sale(
            "pour-2",
            vec![
                line("Віскі 50 мл", 50, &[S1]),
                line("Віскі 100 мл", 100, &[]),
            ],
        ),
    )
    .await;
    set(&s, None, Some(true)).await;
    // Whole lines, so only the repetition can refuse it.
    let whole = |idem: &str| {
        sale(
            idem,
            vec![line("Горілка", 1000, &[S1]), line("Горілка", 1000, &[S1])],
        )
    };
    assert_eq!(
        refused(&r, &whole("whole-1")).await,
        "EXCISE_STAMP_REPEATED"
    );
    let rows = stamp_refusals(&s).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["code"], "EXCISE_STAMP_REPEATED");
    assert_eq!(rows[0]["item_name"], "Віскі 100 мл");
}

/// The same stamp twice in ONE line (a double scan) is refused in both modes.
#[tokio::test]
async fn the_same_stamp_twice_in_one_line_is_refused_in_both_modes() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    for (whole, idem) in [(false, "scan-1"), (true, "scan-2")] {
        set(&s, None, Some(whole)).await;
        assert_eq!(
            refused(&r, &sale(idem, vec![line("Горілка", 2000, &[S1, S1])])).await,
            "EXCISE_STAMP_REPEATED",
            "whole bottles only: {whole}"
        );
    }
    let rows = stamp_refusals(&s).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["stamp"], S1);
}

/// A return is judged like a sale: by default part of a stamped line goes back with its stamp;
/// by whole bottles only that is refused, the whole bottle is not.
#[tokio::test]
async fn a_return_is_judged_like_a_sale_in_both_modes() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    post_ok(
        &r,
        &take_back("ret-1", vec![line("Віскі 50 мл", 500, &[S1])]),
    )
    .await;
    assert_eq!(
        refused(
            &r,
            &take_back("ret-2", vec![line("Горілка", 1000, &[S2, S2])])
        )
        .await,
        "EXCISE_STAMP_REPEATED",
        "a double scan, by default too"
    );
    set(&s, None, Some(true)).await;
    assert_eq!(
        refused(
            &r,
            &take_back("ret-3", vec![line("Віскі 50 мл", 500, &[S1])])
        )
        .await,
        "EXCISE_STAMP_COUNT_MISMATCH"
    );
    post_ok(&r, &take_back("ret-4", vec![line("Горілка", 1000, &[S3])])).await;
    assert_eq!(stamp_refusals(&s).await[1]["command_type"], "RETURN");
    assert_clean(&s).await;
}

/// A stamp that is not well formed — not exactly 4 Latin capitals and 6 digits as given: blank,
/// lower case, a Cyrillic look-alike, a digit or a letter out of place, punctuation, a space inside
/// or around, 9 or 11 characters — is refused in both modes, on a sale and on a return; a
/// well-formed one is taken. Nothing is corrected.
#[tokio::test]
async fn a_stamp_that_is_not_a_stamp_is_refused_in_both_modes() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    let bad = [
        "",
        "   ",
        "abcd123456",
        "АBCD123456",
        "ABC1123456",
        "ABCDE23456",
        "AB.D123456",
        "AB12345678",
        "ABCD 12345",
        " ABCD123456",
        "ABCD123456 ",
        "ABCD12345",
        "ABCD1234567",
    ];
    for whole in [false, true] {
        set(&s, None, Some(whole)).await;
        for (i, stamp) in bad.iter().enumerate() {
            assert_eq!(
                refused(
                    &r,
                    &sale(
                        &format!("bad-{whole}-{i}"),
                        vec![line("Горілка", 1000, &[*stamp])]
                    )
                )
                .await,
                "EXCISE_STAMP_INVALID",
                "whole bottles only: {whole}, stamp {stamp:?}"
            );
        }
        assert_eq!(
            refused(
                &r,
                &take_back(
                    &format!("bad-ret-{whole}"),
                    vec![line("Горілка", 1000, &["abcd123456"])]
                )
            )
            .await,
            "EXCISE_STAMP_INVALID"
        );
    }
    post_ok(
        &r,
        &sale("ok-shape", vec![line("Горілка", 1000, &["ZYXW987654"])]),
    )
    .await;
    assert_clean(&s).await;
}

/// Whether a line needs a stamp is not judged: a line in an excise group without stamps (beer)
/// is accepted in both modes, whatever its quantity.
#[tokio::test]
async fn a_line_without_stamps_on_an_excise_group_is_accepted_in_both_modes() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    set(&s, Some(true), None).await;
    for (whole, idem) in [(false, "beer-1"), (true, "beer-2")] {
        set(&s, None, Some(whole)).await;
        post_ok(&r, &sale(idem, vec![coded("Пиво", 5, 1500, &[])])).await;
    }
    assert!(stamp_refusals(&s).await.is_empty());
}

/// The order of the refusals on one receipt: forbidden group → sale not allowed → УКТ ЗЕД →
/// stamp invalid → stamp repeated → count mismatch — each pinned by fixing the one before. The
/// stamp passes run over the whole receipt: the invalid stamp is in the LAST line and still
/// comes first.
#[tokio::test]
async fn the_refusals_come_in_their_order() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    set(&s, None, Some(true)).await;
    let receipt = |idem: &str,
                   forbidden: bool,
                   coded_beer: bool,
                   invalid: bool,
                   repeated: bool,
                   miscounted: bool| {
        // Miscounted: two bottles by the piece with one stamp.
        let mut lines = vec![
            line(
                "Віскі",
                if miscounted { 2000 } else { 1000 },
                &["DDDD000001"],
            ),
            line(
                "Горілка",
                2000,
                if repeated {
                    &["CCCC000001", "CCCC000001"]
                } else {
                    &["CCCC000001", "CCCC000002"]
                },
            ),
            line(
                "Ром",
                1000,
                if invalid {
                    &["BBBB 00001"]
                } else {
                    &["BBBB000001"]
                },
            ),
        ];
        let mut beer = coded("Пиво", 5, 1000, &[]);
        if !coded_beer {
            beer.as_object_mut().unwrap().remove("uktzed");
        }
        lines.insert(0, beer);
        if forbidden {
            lines.push(line("Пальне", 1000, &[]));
            let last = lines.len() - 1;
            lines[last]["tax_group_1"] = json!(7);
        }
        sale(idem, lines)
    };
    let before = ledger(&s).await;
    let steps = [
        (
            receipt("o-1", true, false, true, true, true),
            "TAX_GROUP_NOT_ALLOWED",
        ),
        (
            receipt("o-2", false, false, true, true, true),
            "EXCISE_SALE_NOT_ALLOWED",
        ),
    ];
    for (cmd, code) in &steps {
        assert_eq!(refused(&r, cmd).await, *code);
    }
    set(&s, Some(true), None).await;
    for (cmd, code) in [
        (
            receipt("o-3", false, false, true, true, true),
            "EXCISE_UKTZED_REQUIRED",
        ),
        (
            receipt("o-4", false, true, true, true, true),
            "EXCISE_STAMP_INVALID",
        ),
        (
            receipt("o-5", false, true, false, true, true),
            "EXCISE_STAMP_REPEATED",
        ),
        (
            receipt("o-6", false, true, false, false, true),
            "EXCISE_STAMP_COUNT_MISMATCH",
        ),
    ] {
        assert_eq!(refused(&r, &cmd).await, code);
    }
    assert_eq!(ledger(&s).await, before, "nothing minted by any refusal");
    post_ok(&r, &receipt("o-7", false, true, false, false, false)).await;
    assert_clean(&s).await;
}

/// The retry of a portion accepted by default (a mixed drink: 0.1 with two stamps) is answered
/// with its document after the register was switched to whole bottles only; a new one is refused.
#[tokio::test]
async fn the_retry_of_an_accepted_portion_is_answered_after_whole_bottles_is_switched_on() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    let mixed = |idem: &str| sale(idem, vec![line("Коктейль 100 мл", 100, &[S1, S2])]);
    let portion = mixed("pour-1");
    let accepted = post_ok(&r, &portion).await;
    set(&s, None, Some(true)).await;
    let again = post_ok(&r, &portion).await;
    assert_eq!(again["document_id"], accepted["document_id"], "{again}");
    assert_eq!(
        refused(&r, &mixed("pour-2")).await,
        "EXCISE_STAMP_COUNT_MISMATCH"
    );
}

// ── the cash console ────────────────────────────────────────────────────────

/// The console no longer counts stamps itself: by default it sells a portion with its stamp and
/// takes part of a stamped line back; by whole bottles only the same portion is refused, in
/// words, by the ingress's rule.
#[tokio::test]
async fn the_console_sells_and_takes_back_a_portion_by_default_but_not_by_whole_bottles() {
    let s = stand().await;
    open_shift(&ingress(&s)).await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(&s.router, get(&format!("/kasa/{FN}/konsol"), Some(&cookie))).await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let portion_with = |key: &str, stamps: &str| -> Vec<(String, String)> {
        [
            ("csrf", csrf.as_str()),
            ("idem", key),
            ("cashier", OPENER),
            ("cashier_pin", "2101"),
            ("name_0", "Віскі 50 мл"),
            ("code_0", "7"),
            ("price_0", "100,00"),
            ("qty_0", "0,05"),
            ("group_0", "1"),
            ("stamps_0", stamps),
            ("pay", "1"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    };
    let portion = |key: &str| portion_with(key, S1);
    let as_pairs = |f: &[(String, String)]| -> Vec<(String, String)> { f.to_vec() };
    let send_form = |path: String, form: Vec<(String, String)>| {
        let router = s.router.clone();
        let cookie = cookie.clone();
        async move {
            let pairs: Vec<(&str, &str)> =
                form.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            send(&router, post(&path, Some(&cookie), &pairs)).await
        }
    };

    let r = send_form(konsol("prodazh"), as_pairs(&portion(&key))).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let sfn: String = sqlx::query_scalar(
        "SELECT server_fiscal_no FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'SELL'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();

    // Part of the portion back, with the line's stamp.
    let ret = konsol("povernennia");
    let page = send(
        &s.router,
        get(&format!("/kasa/{FN}/konsol?chek={sfn}"), Some(&cookie)),
    )
    .await;
    let ret_key = form_field(&page.body, &ret, "idem");
    let back: Vec<(String, String)> = [
        ("csrf", csrf.as_str()),
        ("idem", ret_key.as_str()),
        ("cashier", OPENER),
        ("cashier_pin", "2101"),
        ("chek", sfn.as_str()),
        ("rqty_0", "0,02"),
        ("pay", "1"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let r = send_form(ret.clone(), back).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert_eq!(docs_of(s.db(), "RETURN").await, 1);

    // By whole bottles only (a shop selling by the piece): the same portion is refused by the
    // ingress's rule.
    set(&s, None, Some(true)).await;
    let page = send(&s.router, get(&format!("/kasa/{FN}/konsol"), Some(&cookie))).await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let r = send_form(konsol("prodazh"), portion_with(&key, S2)).await;
    assert_eq!(r.status.as_u16(), 422, "{}", visible_text(&r.body));
    let text = visible_text(&r.body);
    assert!(
        text.contains(
            "каса продає поштучно: ціла кількість і одна акцизна марка на кожну пляшку (код \
             EXCISE_STAMP_COUNT_MISMATCH)"
        ),
        "{text}"
    );
    assert_eq!(docs_of(s.db(), "SELL").await, 1);
}

// ── the setting's two entries ───────────────────────────────────────────────

/// The page shows both settings («ні» by default) with what each is for, and a form carrying only
/// one of them keeps the other; the audit row carries both, with the previous ones.
#[tokio::test]
async fn the_page_shows_both_settings_and_a_change_of_one_keeps_the_other() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(
        &s.router,
        get(&format!("/kasa/{FN}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200);
    assert!(page.body.contains(
        "<legend>Продаж лише цілими пляшками (сувора перевірка акцизних марок)</legend>"
    ));
    assert!(page
        .body
        .contains("name=\"whole_bottles\" value=\"no\" checked>"));
    assert!(page.body.contains("name=\"allowed\" value=\"no\" checked>"));
    // The page escapes `=` (`&#61;`); the words around it.
    let text = visible_text(&page.body);
    assert!(
        text.contains("Вмикайте для магазину, що продає поштучно (кількість ")
            && text.contains("Заклад, що продає за об’ємом (ресторан: кількість ")
            && text.contains("літри), залишає вимкненим."),
        "{text}"
    );

    let action = format!("/kasa/{FN}/nalashtuvannia/aktsyz");
    let r = send(
        &s.router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", &csrf), ("allowed", "yes")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let r = send(
        &s.router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", &csrf), ("whole_bottles", "yes")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains("Продаж лише цілими пляшками: увімкнено."));
    assert!(r
        .body
        .contains("name=\"whole_bottles\" value=\"yes\" checked>"));
    assert!(r.body.contains("name=\"allowed\" value=\"yes\" checked>"));
    assert_eq!(
        excise_sale_settings::get(s.db(), FN).await.unwrap(),
        ExciseSaleSettings {
            allowed: true,
            whole_units_only: true
        },
        "the page's second change kept the first"
    );
    let r = send(
        &s.router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", &csrf), ("whole_bottles", "maybe")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 400);

    let rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT actor, event_payload_json FROM audit_log WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(SETTING_EVENT)
    .fetch_all(s.db())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "the refused form wrote none");
    let second: Value = serde_json::from_str(&rows[1].1).unwrap();
    assert_eq!(rows[1].0.as_deref(), Some("admin_ui"));
    assert_eq!(second["allowed"], true);
    assert_eq!(second["whole_units_only"], true);
    assert_eq!(second["previous"]["allowed"], true);
    assert_eq!(second["previous"]["whole_units_only"], false);
}

/// The hint under the section says what the two settings IN FORCE do, and follows them through
/// all four combinations as the page shows them: the default (no row), then each change re-rendered
/// with the values just stored — the sale of excise groups not carried out (a return still with
/// its УКТ ЗЕД code) or allowed (each such line with its code); stamps not counted (portions
/// possible) or checked strictly (one stamp per bottle); on every register the stamp's shape and
/// once per receipt. The other value's words are absent each time.
#[tokio::test]
async fn the_page_hint_says_what_the_two_settings_in_force_do() {
    const NOT_ALLOWED: &str =
        "Зараз: продаж товарів підакцизних податкових груп не проводиться; повернення — з кодом \
         УКТ ЗЕД;";
    const ALLOWED: &str = "Зараз: продаж товарів підакцизних податкових груп дозволено; кожен \
                           такий рядок — з кодом УКТ ЗЕД;";
    const NOT_COUNTED: &str =
        "; кількість акцизних марок не перевіряється (продаж порціями можливий).";
    const STRICT: &str =
        "; акцизні марки перевіряються суворо (продаж поштучно: марка на кожну пляшку).";
    const EVERY_REGISTER: &str =
        "На кожній касі акцизна марка — 4 латинські літери та 6 цифр і лише один раз у чеку.";
    let says = |body: &str, allowed: bool, whole_units_only: bool| {
        let text = visible_text(body);
        let (sale, not_sale) = if allowed {
            (ALLOWED, NOT_ALLOWED)
        } else {
            (NOT_ALLOWED, ALLOWED)
        };
        let (stamps, not_stamps) = if whole_units_only {
            (STRICT, NOT_COUNTED)
        } else {
            (NOT_COUNTED, STRICT)
        };
        assert!(
            text.contains(sale) && !text.contains(not_sale),
            "allowed: {allowed}: {text}"
        );
        assert!(
            text.contains(stamps) && !text.contains(not_stamps),
            "whole bottles only: {whole_units_only}: {text}"
        );
        assert!(text.contains(EVERY_REGISTER), "{text}");
    };

    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(
        &s.router,
        get(&format!("/kasa/{FN}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200);
    says(&page.body, false, false);

    let action = format!("/kasa/{FN}/nalashtuvannia/aktsyz");
    for (field, value, allowed, whole_units_only) in [
        ("allowed", "yes", true, false),
        ("whole_bottles", "yes", true, true),
        ("allowed", "no", false, true),
    ] {
        let r = send(
            &s.router,
            post(&action, Some(&cookie), &[("csrf", &csrf), (field, value)]),
        )
        .await;
        assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
        assert_eq!(
            excise_sale_settings::get(s.db(), FN).await.unwrap(),
            ExciseSaleSettings {
                allowed,
                whole_units_only
            }
        );
        says(&r.body, allowed, whole_units_only);
    }
}

/// `prro admin set-excise-sale --whole-bottles yes` alone keeps `allowed` as stored, and
/// `--allowed yes` alone keeps `whole_units_only`; neither is a usage error.
#[tokio::test]
async fn the_command_line_changes_one_setting_and_keeps_the_other() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("prro.toml");
    let text = config_toml(dir.path());
    std::fs::write(&cfg_path, &text).expect("write config");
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

    let none = run_set_excise_sale(&cfg_path, FN.to_string(), None, None)
        .await
        .expect_err("nothing to change");
    assert!(
        matches!(none, CfgAdminError::ExciseSaleNothingToChange),
        "{none:?}"
    );
    assert_eq!(none.exit_code(), 64);
    let bad = run_set_excise_sale(&cfg_path, FN.to_string(), None, Some("maybe"))
        .await
        .expect_err("a bad value");
    assert!(
        matches!(&bad, CfgAdminError::InvalidExciseSale(v) if v == "maybe"),
        "{bad:?}"
    );

    let main_db = dir.path().join("main.db");
    run_set_excise_sale(&cfg_path, FN.to_string(), None, Some("yes"))
        .await
        .expect("whole bottles only");
    assert_eq!(
        stored(&main_db).await,
        ExciseSaleSettings {
            allowed: false,
            whole_units_only: true
        },
        "allowed kept (the default)"
    );
    run_set_excise_sale(&cfg_path, FN.to_string(), Some("yes"), None)
        .await
        .expect("allowed");
    assert_eq!(
        stored(&main_db).await,
        ExciseSaleSettings {
            allowed: true,
            whole_units_only: true
        },
        "whole bottles only kept"
    );
    run_set_excise_sale(&cfg_path, FN.to_string(), Some("no"), Some("no"))
        .await
        .expect("both");
    assert_eq!(stored(&main_db).await, ExciseSaleSettings::DEFAULT);
}

/// The register's settings as the command left them in the main database at `path`.
async fn stored(path: &std::path::Path) -> ExciseSaleSettings {
    let pool = prro::db::open_pool(path).await.expect("reopen");
    let v = excise_sale_settings::get(&pool, FN).await.unwrap();
    pool.close().await;
    v
}
