//! A replay of a recorded request is answered, not judged again (the fuzzer's link lane,
//! FINDING-4; frozen invariant 4 — idempotency).
//!
//! The guards that run before the inbox and read state that changes (the drawer, the shift, the
//! register's settings) judge a NEW request only. A request whose key is already recorded was
//! judged when it was first converted: the inbox answers it — a replay, or a conflict when the
//! same key comes with another body. A point of sale that lost the answer to a return, a cash-out
//! or a card cash advance must not be told "not enough cash" about a document that exists.
//!
//! Over the console stand, at the register's REST listener: the one production write path, real
//! migrated databases, a stub tax service that accepts everything (nothing contacts a real
//! server). Settings are changed through the same admin actions the operator uses.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::HashSet;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::Utc;
use console_stand::*;
use prro::admin_w4_z0::{
    add_driver_mapping, add_payment_method, add_tax_group, remove_driver_mapping,
    remove_payment_method, remove_tax_group, update_payment_method, update_tax_rate,
    AddTaxGroupArgs,
};
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::db::repositories::ingress_inbox::{self, InboxInsertOutcome, InboxRow, NewInboxEntry};
use prro::runtime::ingress::convert::convert_to_signer_payload;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::server::{router, IngressState};
use serde_json::{json, Value};
use tower::ServiceExt;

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

// ── commands ────────────────────────────────────────────────────────────────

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

fn service_in(idem: &str, kop: u64) -> Value {
    command("SERVICE_IN", idem, totals_only(kop, 0))
}

fn service_out(idem: &str, kop: u64) -> Value {
    command("SERVICE_OUT", idem, totals_only(0, kop))
}

/// One good of `kop` in tax group `group`.
fn goods(kop: u64, group: u8) -> Value {
    json!([{"name": "Товар", "quantity_milli": 1000, "price_kopecks": kop,
            "tax_group_1": group, "tax_group_2": 0, "article_code": 101}])
}

/// A return of one good of `kop`, paid back in cash.
fn cash_return(idem: &str, kop: u64) -> Value {
    command(
        "RETURN",
        idem,
        json!({
            "direction": "RETURN",
            "goods": goods(kop, 1),
            "payments": [{"type": "CASH", "amount_kopecks": kop}],
            "totals": {"sale_kopecks": 0, "return_kopecks": kop},
        }),
    )
}

/// A sale of one good of `kop` in group `group`, paid by the one leg `payment`.
fn sale(idem: &str, kop: u64, group: u8, payment: Value) -> Value {
    command(
        "SELL",
        idem,
        json!({
            "direction": "SALE",
            "goods": goods(kop, group),
            "payments": [payment],
            "totals": {"sale_kopecks": kop, "return_kopecks": 0},
        }),
    )
}

/// A payment by the register's form number `index`.
fn form(index: u8, kop: u64) -> Value {
    json!({"type": "FORM", "form_index": index, "amount_kopecks": kop})
}

/// What the bank terminal answered for a payment by form `index`.
fn slip(index: u8) -> Value {
    json!({
        "payment_form_index": index, "merchant_id": "M-1", "terminal_id": "T-1",
        "operation_type": "PURCHASE", "pan": "**** 4242", "approval_code": "APPR1",
        "payment_system": "Visa", "transaction_code": "RRN-1", "fee_kopecks": 0,
        "cashier_signature_placeholder": false, "cardholder_signature_placeholder": false,
    })
}

/// Cash paid out against a card (form 2).
fn cash_advance(idem: &str, kop: u64) -> Value {
    command(
        "CASH_ADVANCE_EPZ",
        idem,
        json!({
            "direction": "SALE",
            "goods": [],
            "payments": [{"type": "CASHLESS_1", "amount_kopecks": kop, "acquirer_slip": slip(2)}],
            "totals": {"sale_kopecks": 0, "return_kopecks": 0},
        }),
    )
}

/// The three commands that pay cash out of the drawer.
const CASH_OUTS: [fn(&str, u64) -> Value; 3] = [cash_return, service_out, cash_advance];

// ── the register ────────────────────────────────────────────────────────────

/// A fresh register, its shift open, `drawer_kop` put into the drawer.
async fn opened(drawer_kop: u64) -> (Stand, Router) {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post_ok(&r, &command("SHIFT_OPEN", "open", totals_only(0, 0))).await;
    if drawer_kop > 0 {
        post_ok(&r, &service_in("float", drawer_kop)).await;
    }
    (s, r)
}

async fn close_shift(r: &Router) {
    post_ok(r, &command("Z_REPORT", "z", totals_only(0, 0))).await;
}

async fn drawer(s: &Stand) -> i64 {
    prro::services::cash_ledger::cash_on_hand_for_fn(s.db(), FN)
        .await
        .expect("cash on hand")
}

/// `(documents, inbox rows, next local number)` of the register.
async fn ledger(s: &Stand) -> (i64, i64, i64) {
    (
        count(
            s.db(),
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
        )
        .await,
        count(
            s.db(),
            "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ?",
        )
        .await,
        count(
            s.db(),
            "SELECT next_lnd FROM node_state WHERE fiscal_number = ?",
        )
        .await,
    )
}

async fn assert_clean(s: &Stand) {
    let v = prro::db::invariant_scan::scan(s.db()).await.unwrap();
    assert!(v.is_empty(), "invariant_scan is clean: {v:#?}");
}

/// The retry of an issued `cmd` is answered exactly what the first request was, and nothing new
/// is recorded, minted or sent.
async fn answered_as_before(s: &Stand, r: &Router, cmd: &Value, first: &Value) {
    let before = (ledger(s).await, s.dps.sent());
    let (status, again) = post_raw(r, cmd).await;
    assert_eq!(status, StatusCode::OK, "the retry of {cmd} -> {again}");
    assert_eq!(&again, first, "the retry is answered as the first request");
    assert_eq!(
        (ledger(s).await, s.dps.sent()),
        before,
        "nothing new minted"
    );
    assert_clean(s).await;
}

/// `cmd` is answered `(status, code)`; nothing is recorded, minted or sent.
async fn answered_with(s: &Stand, r: &Router, cmd: &Value, status: u16, code: &str) -> Value {
    let before = (ledger(s).await, s.dps.sent());
    let (got, v) = post_raw(r, cmd).await;
    assert_eq!(
        (got.as_u16(), v["error_code"].as_str()),
        (status, Some(code)),
        "{cmd} -> {v}"
    );
    assert_eq!(
        (ledger(s).await, s.dps.sent()),
        before,
        "nothing new minted"
    );
    v
}

/// The same key with another payload: `409 IDEMPOTENCY_CONFLICT` naming the recorded request.
async fn conflicts(s: &Stand, r: &Router, cmd: &Value, first: &Value) {
    let v = answered_with(s, r, cmd, 409, "IDEMPOTENCY_CONFLICT").await;
    assert_eq!(
        v["request_id"], first["request_id"],
        "the conflict names the recorded request: {v}"
    );
}

// ── the drawer ──────────────────────────────────────────────────────────────

/// `make(100.00)` is issued with 150.00 in the drawer, the other 50.00 is taken out: the retry
/// is answered with the document.
async fn retry_over_an_emptied_drawer(make: fn(&str, u64) -> Value) {
    let (s, r) = opened(15_000).await;
    let cmd = make("lost", 10_000);
    let first = post_ok(&r, &cmd).await;
    post_ok(&r, &service_out("rest", 5_000)).await;
    assert_eq!(drawer(&s).await, 0);
    answered_as_before(&s, &r, &cmd, &first).await;
}

/// `make(100.00)` is issued and the shift is closed: the retry is answered with the document.
async fn retry_after_the_shift_closed(make: fn(&str, u64) -> Value) {
    let (s, r) = opened(25_000).await;
    let cmd = make("lost", 10_000);
    let first = post_ok(&r, &cmd).await;
    close_shift(&r).await;
    assert_eq!(shift_state(s.db()).await, "CLOSED");
    answered_as_before(&s, &r, &cmd, &first).await;
}

#[tokio::test]
async fn the_retry_of_a_return_is_answered_over_an_emptied_drawer() {
    retry_over_an_emptied_drawer(cash_return).await;
}

#[tokio::test]
async fn the_retry_of_a_return_is_answered_after_the_shift_closed() {
    retry_after_the_shift_closed(cash_return).await;
}

#[tokio::test]
async fn the_retry_of_a_service_out_is_answered_over_an_emptied_drawer() {
    retry_over_an_emptied_drawer(service_out).await;
}

#[tokio::test]
async fn the_retry_of_a_service_out_is_answered_after_the_shift_closed() {
    retry_after_the_shift_closed(service_out).await;
}

#[tokio::test]
async fn the_retry_of_a_cash_advance_is_answered_over_an_emptied_drawer() {
    retry_over_an_emptied_drawer(cash_advance).await;
}

#[tokio::test]
async fn the_retry_of_a_cash_advance_is_answered_after_the_shift_closed() {
    retry_after_the_shift_closed(cash_advance).await;
}

/// Offline the same: the retry of a return issued offline gives its offline number again.
#[tokio::test]
async fn the_retry_of_an_offline_return_is_answered_over_an_emptied_drawer() {
    let (s, r) = opened(15_000).await;
    let codes: Vec<String> = (0..20).map(|i| format!("cOde-{i:02}_x")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    prro::admin::go_offline(s.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
    let cmd = cash_return("lost", 10_000);
    let first = post_ok(&r, &cmd).await;
    assert_eq!(first["issued_offline"], true, "{first}");
    post_ok(&r, &service_out("rest", 5_000)).await;
    assert_eq!(drawer(&s).await, 0);
    answered_as_before(&s, &r, &cmd, &first).await;
}

/// A NEW request in the same states is judged by today's drawer, as before: refused
/// `CASH_INSUFFICIENT`, nothing recorded — with the shift open and with it closed, and again
/// under the same key (a refusal before the inbox records nothing).
#[tokio::test]
async fn a_new_cash_out_over_the_drawer_is_still_refused() {
    let (s, r) = opened(15_000).await;
    for (i, make) in CASH_OUTS.into_iter().enumerate() {
        post_ok(&r, &make(&format!("issued-{i}"), 5_000)).await;
    }
    assert_eq!(drawer(&s).await, 0);
    for (i, make) in CASH_OUTS.into_iter().enumerate() {
        let cmd = make(&format!("new-{i}"), 5_000);
        answered_with(&s, &r, &cmd, 422, "CASH_INSUFFICIENT").await;
        answered_with(&s, &r, &cmd, 422, "CASH_INSUFFICIENT").await;
    }
    close_shift(&r).await;
    for (i, make) in CASH_OUTS.into_iter().enumerate() {
        let cmd = make(&format!("closed-{i}"), 5_000);
        answered_with(&s, &r, &cmd, 422, "CASH_INSUFFICIENT").await;
    }
    assert_clean(&s).await;
}

/// The key of an issued cash-out with ANOTHER sum over an emptied drawer is a conflict — not a
/// replay, and not "not enough cash".
#[tokio::test]
async fn the_same_key_with_another_body_is_still_a_conflict() {
    let (s, r) = opened(15_000).await;
    let mut issued = Vec::new();
    for (i, make) in CASH_OUTS.into_iter().enumerate() {
        issued.push(post_ok(&r, &make(&format!("key-{i}"), 5_000)).await);
    }
    assert_eq!(drawer(&s).await, 0);
    for (i, make) in CASH_OUTS.into_iter().enumerate() {
        conflicts(&s, &r, &make(&format!("key-{i}"), 4_000), &issued[i]).await;
    }
    assert_clean(&s).await;
}

/// Record `cmd` in the inbox as the ingress does, without carrying it out.
async fn recorded(s: &Stand, cmd: &Value) -> InboxRow {
    let parsed: CanonicalCommand = serde_json::from_value(cmd.clone()).unwrap();
    let converted = convert_to_signer_payload(&parsed, FN, s.db(), s.app.db_secure())
        .await
        .expect("passes the pre-inbox check");
    let entry = NewInboxEntry {
        request_id: *uuid::Uuid::now_v7().as_bytes(),
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: cmd["command_type"].as_str().unwrap().into(),
        idempotency_key: cmd["idempotency_key"].as_str().unwrap().into(),
        payload_json: converted.payload_json,
        payload_sha256_canonical: converted.payload_sha256_canonical,
        correlation_id: None,
        signed_by_cashier_id: Some(OPENER.into()),
        driver_id: Some(DRIVER.into()),
        business_ts: Some(Utc::now().to_rfc3339()),
        total_sum_kop: None,
    };
    match ingress_inbox::insert(s.db(), &entry).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("a new inbox row, got {other:?}"),
    }
}

/// A request recorded but not finished keeps the inbox's own answer for its state, whatever the
/// drawer holds now: `NEW` and `PROCESSING` without a document — `202 IN_PROGRESS`; `REJECTED`
/// (here by the write path's own cash check, under the lease) — `422 INBOX_REJECTED`.
#[tokio::test]
async fn an_unfinished_request_keeps_the_inbox_answer_of_its_state() {
    let (s, r) = opened(10_000).await;
    let cmd = service_out("late", 10_000);
    let row = recorded(&s, &cmd).await;
    post_ok(&r, &service_out("first", 1)).await;
    assert_eq!(drawer(&s).await, 9_999);

    answered_with(&s, &r, &cmd, 202, "IN_PROGRESS").await;

    let set_status = |status: &'static str| {
        sqlx::query("UPDATE ingress_inbox SET status = ? WHERE request_id = ?")
            .bind(status)
            .bind(row.request_id.to_vec())
            .execute(s.db())
    };
    set_status("PROCESSING").await.unwrap();
    answered_with(&s, &r, &cmd, 202, "IN_PROGRESS").await;
    set_status("NEW").await.unwrap();

    let err = s
        .write_path
        .fiscalize(&row)
        .await
        .expect_err("refused under the lease");
    assert!(
        format!("{err:?}").contains("CASH_INSUFFICIENT_IN_LEASE"),
        "{err:?}"
    );
    answered_with(&s, &r, &cmd, 422, "INBOX_REJECTED").await;
    assert_clean(&s).await;
}

// ── the register's settings ─────────────────────────────────────────────────

/// The registers with a REST listener — whose forms 1..4 the admin actions protect.
fn rest_registers() -> HashSet<String> {
    HashSet::from([FN.to_string()])
}

/// A new payment form of the register.
async fn add_form(s: &Stand, index: i64, name: &str, cash: bool) {
    add_payment_method(
        s.db(),
        s.app.db_secure(),
        &rest_registers(),
        FN,
        index,
        name,
        cash,
    )
    .await
    .expect("a new payment form");
}

/// Form `index` becomes a cash one / a non-cash one.
async fn set_form_class(s: &Stand, index: i64, cash: bool) {
    update_payment_method(
        s.db(),
        s.app.db_secure(),
        &rest_registers(),
        FN,
        index,
        None,
        Some(cash),
    )
    .await
    .expect("the form's class");
}

/// The register's settings gain a forbidden group (`ДБ`) under the number the point of sale sent
/// for an issued sale (its own number, mapped to group 1 then, not mapped now): the retry is
/// answered with the sale, a new sale is refused.
#[tokio::test]
async fn the_retry_of_a_sale_is_answered_after_its_group_number_became_forbidden() {
    let s = stand_with(false).await;
    add_driver_mapping(s.db(), s.app.db_secure(), DRIVER, 12, 1, None)
        .await
        .expect("the point of sale's number 12 is group 1");
    let r = ingress(&s);
    post_ok(&r, &command("SHIFT_OPEN", "open", totals_only(0, 0))).await;
    let cash = json!({"type": "CASH", "amount_kopecks": 10_000});
    let cmd = sale("lost", 10_000, 12, cash.clone());
    let first = post_ok(&r, &cmd).await;
    close_shift(&r).await;

    remove_tax_group(s.db(), s.app.db_secure(), FN, 7)
        .await
        .expect("ДБ leaves number 7");
    add_tax_group(
        s.db(),
        s.app.db_secure(),
        AddTaxGroupArgs {
            fn_id: FN.into(),
            tx_num: 12,
            letter: "ДБ".into(),
            dtpr: 7.5,
            txpr: 0.0,
            txal: 2,
        },
    )
    .await
    .expect("ДБ under number 12");
    // While the number is mapped to group 1 it is group 1, whatever the table has under it.
    remove_driver_mapping(s.db(), s.app.db_secure(), DRIVER, 12)
        .await
        .expect("the point of sale's number 12 is group 12");

    answered_with(
        &s,
        &r,
        &sale("new", 10_000, 12, cash),
        422,
        "TAX_GROUP_NOT_ALLOWED",
    )
    .await;
    answered_as_before(&s, &r, &cmd, &first).await;
}

/// A payment form is removed after a sale paid by it: the retry is answered with the sale, a new
/// sale by that form is refused.
#[tokio::test]
async fn the_retry_of_a_sale_is_answered_after_its_payment_form_was_removed() {
    let (s, r) = opened(0).await;
    add_form(&s, 5, "Термінал 2", false).await;
    let cmd = sale("lost", 10_000, 1, form(5, 10_000));
    let first = post_ok(&r, &cmd).await;
    close_shift(&r).await;
    remove_payment_method(s.db(), s.app.db_secure(), &rest_registers(), FN, 5)
        .await
        .expect("the form is removed");

    answered_with(
        &s,
        &r,
        &sale("new", 10_000, 1, form(5, 10_000)),
        422,
        "INACTIVE_PAYMENT_METHOD",
    )
    .await;
    answered_as_before(&s, &r, &cmd, &first).await;
}

/// `cmd` is issued, then form `index`'s class becomes `cash`: a payload converted now differs
/// from the recorded one, so the retry is the inbox's conflict (as after a form's rename), not
/// the refusal `code` a new request gets — which says that no such receipt exists.
async fn retry_after_the_forms_class_changed(
    s: &Stand,
    r: &Router,
    make: impl Fn(&str) -> Value,
    index: i64,
    cash: bool,
    code: &str,
) {
    let first = post_ok(r, &make("lost")).await;
    close_shift(r).await;
    set_form_class(s, index, cash).await;
    answered_with(s, r, &make("new"), 422, code).await;
    conflicts(s, r, &make("lost"), &first).await;
    assert_clean(s).await;
}

#[tokio::test]
async fn the_retry_of_a_sale_with_a_slip_reaches_the_inbox_after_its_form_became_cash() {
    let (s, r) = opened(0).await;
    add_form(&s, 5, "Термінал 2", false).await;
    let make = |idem: &str| {
        let mut leg = form(5, 10_000);
        leg["acquirer_slip"] = slip(5);
        sale(idem, 10_000, 1, leg)
    };
    retry_after_the_forms_class_changed(&s, &r, make, 5, true, "ACQUIRER_SLIP_ON_CASH").await;
}

#[tokio::test]
async fn the_retry_of_a_large_sale_reaches_the_inbox_after_its_form_became_cash() {
    let (s, r) = opened(0).await;
    add_form(&s, 5, "Термінал 2", false).await;
    let make = |idem: &str| sale(idem, 6_000_000, 1, form(5, 6_000_000));
    retry_after_the_forms_class_changed(&s, &r, make, 5, true, "CASH_CAP_EXCEEDED").await;
}

#[tokio::test]
async fn the_retry_of_a_sale_with_change_reaches_the_inbox_after_its_form_became_non_cash() {
    let (s, r) = opened(0).await;
    add_form(&s, 5, "Готівка 2", true).await;
    let make = |idem: &str| sale(idem, 10_000, 1, form(5, 20_000));
    retry_after_the_forms_class_changed(&s, &r, make, 5, false, "CHANGE_EXCEEDS_CASH").await;
}

/// What the ingress answers a new `cmd`: the status and the refusal's code (`""` — accepted).
async fn answer(r: &Router, cmd: &Value) -> (u16, String) {
    let (status, v) = post_raw(r, cmd).await;
    let code = v["error_code"].as_str().unwrap_or_default().to_string();
    (status.as_u16(), code)
}

/// A payment form that takes no sale by card takes no cash advance by card either: a removed form
/// (5) and a cash one (6). The same leg — the form, the sum, the terminal's slip — in both.
#[tokio::test]
async fn a_cash_advance_is_refused_on_a_form_that_refuses_a_sale() {
    let s = stand_with(false).await;
    add_form(&s, 5, "Термінал 2", false).await;
    remove_payment_method(s.db(), s.app.db_secure(), &rest_registers(), FN, 5)
        .await
        .expect("the form is removed");
    add_form(&s, 6, "Готівка 2", true).await;
    let r = ingress(&s);
    post_ok(&r, &command("SHIFT_OPEN", "open", totals_only(0, 0))).await;
    post_ok(&r, &service_in("float", 50_000)).await;

    let mut sales = Vec::new();
    let mut advances = Vec::new();
    for index in [5, 6] {
        let mut leg = form(index, 10_000);
        leg["acquirer_slip"] = slip(index);
        let mut advance = cash_advance(&format!("advance-{index}"), 10_000);
        advance["payload"]["payments"] = json!([leg.clone()]);
        sales.push(answer(&r, &sale(&format!("sale-{index}"), 10_000, 1, leg)).await);
        advances.push(answer(&r, &advance).await);
    }
    assert_eq!(
        sales,
        [
            (422, "INACTIVE_PAYMENT_METHOD".to_string()),
            (422, "ACQUIRER_SLIP_ON_CASH".to_string()),
        ],
        "fixture: what refuses the sale"
    );
    assert_eq!(
        advances,
        sales,
        "the cash advance is answered as the sale; cash advances issued: {}",
        docs_of(s.db(), "CASH_ADVANCE_EPZ").await
    );
    assert_clean(&s).await;
}

/// A cash advance on the register's own card form (5) is issued under that form's name; what
/// contradicts itself or is above the largest single payment is refused as in a sale; and the
/// retry of the issued one is answered with the document after the form was removed.
#[tokio::test]
async fn a_cash_advance_is_judged_by_its_payment_form_as_a_sale_is() {
    let (s, r) = opened(50_000).await;
    add_form(&s, 5, "Термінал 2", false).await;
    let by = |idem: &str, leg: Value| {
        let mut advance = cash_advance(idem, 10_000);
        advance["payload"]["payments"] = json!([leg]);
        advance
    };
    let leg = |index: u8, kop: u64, slip_of: u8| {
        let mut leg = form(index, kop);
        leg["acquirer_slip"] = slip(slip_of);
        leg
    };

    let cmd = by("issued", leg(5, 10_000, 5));
    let first = post_ok(&r, &cmd).await;
    let payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM fiscal_documents WHERE doc_type = 'CASH_ADVANCE_EPZ'",
    )
    .fetch_one(s.db())
    .await
    .unwrap();
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(
        (&payload["paymentid"], &payload["pay_name"]),
        (&json!(5), &json!("Термінал 2")),
        "{payload}"
    );

    for (idem, leg, code) in [
        (
            "other-form",
            leg(5, 10_000, 2),
            "ACQUIRER_SLIP_FORM_MISMATCH",
        ),
        ("no-form", leg(9, 10_000, 9), "MISSING_PAYMENT_METHOD"),
        ("too-much", leg(5, 10_000_000_000, 5), "VALUE_OVERFLOW"),
    ] {
        answered_with(&s, &r, &by(idem, leg.clone()), 422, code).await;
        answered_with(&s, &r, &sale(idem, 10_000, 1, leg), 422, code).await;
    }

    close_shift(&r).await;
    remove_payment_method(s.db(), s.app.db_secure(), &rest_registers(), FN, 5)
        .await
        .expect("the form is removed");
    answered_as_before(&s, &r, &cmd, &first).await;
}

/// A shift is opened between the look of a tax rate's change ("is the shift closed?") and its
/// write: the change is refused, or it waits — the shift's receipts are under one set of rates and
/// its Z is issued.
///
/// The change is stopped between the two from outside: somebody else is writing the secure
/// database, so its write waits (SQLite's busy timeout, 5 s) while its reads do not.
#[tokio::test]
async fn a_tax_rate_does_not_change_under_a_shift_opened_meanwhile() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    let cash = json!({"type": "CASH", "amount_kopecks": 10_000});
    let opened = tokio::sync::Notify::new();

    let mut writer = s.app.db_secure().acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let (change, (), ()) = tokio::join!(
        update_tax_rate(s.db(), s.app.db_secure(), FN, 1, None, Some(7.0), None),
        async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await; // it has looked
            post_ok(&r, &command("SHIFT_OPEN", "open", totals_only(0, 0))).await;
            post_ok(&r, &sale("before", 10_000, 1, cash.clone())).await;
            opened.notify_one();
        },
        async {
            // An opening that waits for the change is not waited for.
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(3), opened.notified()).await;
            sqlx::query("COMMIT").execute(&mut *writer).await.unwrap();
        }
    );
    post_ok(&r, &sale("after", 10_000, 1, cash.clone())).await;
    // The X takes the same sums as the Z, and names what is wrong with them.
    let x = answer(&r, &command("X_REPORT", "x", totals_only(0, 0))).await;
    let z = answer(&r, &command("Z_REPORT", "z", totals_only(0, 0))).await;
    assert_eq!(
        [x, z],
        [(200, String::new()), (200, String::new())],
        "the shift's X and Z; the change of the rate: {change:?}; the shift: {}",
        shift_state(s.db()).await
    );
    assert_clean(&s).await;
}

/// A tax table that did change under an open shift (written past the settings' own door, as an older
/// version could): the Z names the cause, as the X does, and nothing is issued.
#[tokio::test]
async fn the_z_names_a_changed_tax_table_as_the_x_does() {
    let (s, r) = opened(0).await;
    let cash = json!({"type": "CASH", "amount_kopecks": 10_000});
    post_ok(&r, &sale("before", 10_000, 1, cash.clone())).await;
    sqlx::query("UPDATE tax_groups SET txpr = 7.0 WHERE fn = ? AND tx_num = 1")
        .bind(FN)
        .execute(s.app.db_secure())
        .await
        .unwrap();
    post_ok(&r, &sale("after", 10_000, 1, cash)).await;

    let sent = s.dps.sent();
    let x = answer(&r, &command("X_REPORT", "x", totals_only(0, 0))).await;
    let z = answer(&r, &command("Z_REPORT", "z", totals_only(0, 0))).await;
    assert_eq!(x, (500, "TAX_CONFIG_DRIFT".to_string()));
    assert_eq!(z, x);
    let cause: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'INLINE_Z_AGGREGATE_ERROR'",
    )
    .fetch_one(s.db())
    .await
    .unwrap();
    assert!(
        cause.contains("TAX_CONFIG_DRIFT") && cause.contains("\"cause\""),
        "{cause}"
    );
    assert_eq!((docs_of(s.db(), "Z_REPORT").await, s.dps.sent()), (0, sent));
    assert_eq!(shift_state(s.db()).await, "OPENED");
}
