//! Migration 054 — a register's "sale of excisable goods is allowed" setting and the ingress's
//! excise guard (operator decision 2026-12-16; Law № 3817-IX: from 1 January 2027 a sale of
//! excisable goods through a register that is not in the licensees' register is fined 200 % of the
//! goods, at least 85 minimum wages).
//!
//! Over the console stand (the one production write path, real migrated databases, the default
//! tax table, a stub tax service that accepts everything — nothing contacts a real server), at the
//! register's REST listener, its console and its settings page:
//!
//! - an excise group is a group whose levy is an excise (the default table's `ГА` 4 and `ГБ` 5);
//!   `ДА` (6, the 7.5 % pension-fund charge) is not, and `ДБ` (7) stays refused first;
//! - a SALE with an excise line on a register not allowed to sell excisable goods (no row — the
//!   default) is refused `EXCISE_SALE_NOT_ALLOWED` before anything is minted: no inbox row, no
//!   document, no local number; the refusal is audited; its retry stays refused;
//! - an excise line needs its УКТ ЗЕД code (`EXCISE_UKTZED_REQUIRED`), on a sale and a return; a
//!   return needs no permission; on a sale the permission is judged first;
//! - an excise group reached through `tax_group_2` in dual-tax mode is judged too;
//! - the setting turned on and off again refuses again; the retry of a sale accepted before it
//!   was switched off is answered with its document, not refused;
//! - the page and `prro admin set-excise-sale` write the same row and audit row.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::admin_w4_z0::{
    add_driver_mapping, run_set_excise_sale, set_excise_sale_by, CfgAdminError,
};
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::db::repositories::excise_sale_settings;
use prro::runtime::ingress::convert::{excise_warnings_of, ExciseWarningKind};
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::write_path::tax_summary::Levy;
use serde_json::{json, Value};
use tower::ServiceExt;

const SETTING_EVENT: &str = "ADMIN_FN_EXCISE_SALE_SET";
const REFUSAL_EVENT: &str = "INGRESS_EXCISE_REFUSED";
/// A УКТ ЗЕД code of beer (any non-blank code is taken; the shape is not this guard's).
const CODE: &str = "2203001000";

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

/// The refusal's `(code, message)`, asserted 422.
async fn refused(r: &Router, cmd: &Value) -> (String, String) {
    let (status, v) = post_raw(r, cmd).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "expected refused: {cmd} -> {v}"
    );
    (
        v["error_code"].as_str().expect("error_code").to_string(),
        v["error_message"].as_str().unwrap_or_default().to_string(),
    )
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

fn totals_only() -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}})
}

/// One line of 100.00 in `group` (and `second`), with or without a УКТ ЗЕД code.
fn line(name: &str, group: u8, second: u8, uktzed: Option<&str>) -> Value {
    let mut l = json!({"name": name, "quantity_milli": 1000, "price_kopecks": 10000,
                       "tax_group_1": group, "tax_group_2": second, "article_code": 7});
    if let Some(code) = uktzed {
        l["uktzed"] = json!(code);
    }
    l
}

/// A sale of `lines`, paid in cash.
fn sale(idem: &str, lines: Vec<Value>) -> Value {
    let total = 10000 * lines.len() as u64;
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

/// A return of `lines`, paid back by card (the drawer is not this test's business).
fn take_back(idem: &str, lines: Vec<Value>) -> Value {
    let total = 10000 * lines.len() as u64;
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

/// A dual-tax sale: the line in group 1 and, second, in `second`.
fn dual_sale(idem: &str, second: u8, uktzed: Option<&str>) -> Value {
    let mut cmd = sale(idem, vec![line("Пиво", 1, second, uktzed)]);
    cmd["payload"]["dual_tax_mode"] = json!({"tax_group_1": 1, "tax_group_2": second});
    cmd
}

async fn open_shift(r: &Router) {
    post_ok(r, &command("SHIFT_OPEN", "open-1", totals_only())).await;
}

async fn allow(s: &Stand, allowed: bool) {
    set_excise_sale_by(s.db(), FN, Some(allowed), None, None)
        .await
        .expect("the setting");
}

/// One number the register's `sql` (binding its fiscal number) reads.
async fn scalar(s: &Stand, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(s.db())
        .await
        .unwrap()
}

async fn sales(s: &Stand) -> i64 {
    scalar(
        s,
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL'",
    )
    .await
}

async fn returns(s: &Stand) -> i64 {
    scalar(
        s,
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'RETURN'",
    )
    .await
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

/// The payloads of the excise refusals audited, oldest first.
async fn refusal_rows(s: &Stand) -> Vec<Value> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT entity_id, severity, event_payload_json FROM audit_log WHERE event_type = ? \
         ORDER BY audit_id",
    )
    .bind(REFUSAL_EVENT)
    .fetch_all(s.db())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(entity, severity, payload)| {
            assert_eq!(entity, FN, "the register's journal");
            assert_eq!(severity, "WARNING");
            serde_json::from_str(&payload).unwrap()
        })
        .collect()
}

async fn assert_clean(s: &Stand) {
    let v = prro::db::invariant_scan::scan(s.db()).await.unwrap();
    assert!(v.is_empty(), "invariant_scan is clean: {v:#?}");
}

// ── the guard at the REST listener ──────────────────────────────────────────

/// No row (the default): a sale in `ГБ` with its code is refused before anything is minted —
/// no inbox row, no document, no local number — named by its line, group and letter, and
/// audited; its retry under the same key is refused again, and audited again.
#[tokio::test]
async fn not_allowed_by_default_an_excise_sale_is_refused_before_anything_is_minted() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    assert_eq!(
        excise_sale_settings::get_stored(s.db(), FN).await.unwrap(),
        None,
        "a fresh register has no row"
    );
    let before = ledger(&s).await;

    let cmd = sale("sale-1", vec![line("Пиво", 5, 0, Some(CODE))]);
    let (code, message) = refused(&r, &cmd).await;
    assert_eq!(code, "EXCISE_SALE_NOT_ALLOWED");
    assert!(
        message.contains("\"Пиво\"") && message.contains("tax group 5") && message.contains("ГБ"),
        "{message}"
    );
    assert_eq!(ledger(&s).await, before, "nothing minted, no lnd consumed");

    let rows = refusal_rows(&s).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["code"], "EXCISE_SALE_NOT_ALLOWED");
    assert_eq!(rows[0]["command_type"], "SELL");
    assert_eq!(rows[0]["idempotency_key"], "sale-1");
    assert_eq!(rows[0]["item_name"], "Пиво");
    assert_eq!(rows[0]["tax_group"], 5);
    assert_eq!(rows[0]["letter"], "ГБ");

    // The same request again: refused again, nothing minted.
    assert_eq!(refused(&r, &cmd).await.0, "EXCISE_SALE_NOT_ALLOWED");
    assert_eq!(ledger(&s).await, before);
    assert_eq!(refusal_rows(&s).await.len(), 2);
    assert_eq!(
        prro::admin_ui::glossary::audit_event(REFUSAL_EVENT),
        Some(
            "документ не видано: продаж підакцизних товарів на касі не дозволено або немає коду \
             УКТ ЗЕД"
        )
    );
    assert_clean(&s).await;
}

/// Allowed: an excise sale with its code is issued; without its code (absent or blank) it is
/// refused `EXCISE_UKTZED_REQUIRED`, naming the first line without one.
#[tokio::test]
async fn allowed_an_excise_sale_is_issued_with_its_code_and_refused_without() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    allow(&s, true).await;

    post_ok(
        &r,
        &sale(
            "sale-1",
            vec![line("Вино", 4, 0, Some(CODE)), line("Хліб", 1, 0, None)],
        ),
    )
    .await;
    assert_eq!(sales(&s).await, 1);

    let before = ledger(&s).await;
    for (idem, code) in [("sale-2", None), ("sale-3", Some("   "))] {
        let (refusal, message) = refused(
            &r,
            &sale(
                idem,
                vec![line("Пиво", 5, 0, Some(CODE)), line("Вино", 4, 0, code)],
            ),
        )
        .await;
        assert_eq!(refusal, "EXCISE_UKTZED_REQUIRED", "{idem}");
        assert!(
            message.contains("\"Вино\"") && message.contains("tax group 4"),
            "{idem}: {message}"
        );
    }
    assert_eq!(ledger(&s).await, before, "nothing minted");
    assert_eq!(refusal_rows(&s).await.len(), 2);
    assert_clean(&s).await;
}

/// A return needs no permission — the fine is for selling — but its excise line needs its code.
#[tokio::test]
async fn a_return_needs_the_code_but_not_the_permission() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;

    post_ok(
        &r,
        &take_back("ret-1", vec![line("Пиво", 5, 0, Some(CODE))]),
    )
    .await;
    assert_eq!(returns(&s).await, 1);

    let before = ledger(&s).await;
    let (code, _) = refused(&r, &take_back("ret-2", vec![line("Пиво", 5, 0, None)])).await;
    assert_eq!(code, "EXCISE_UKTZED_REQUIRED");
    assert_eq!(ledger(&s).await, before);
    let rows = refusal_rows(&s).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["command_type"], "RETURN");
    assert_clean(&s).await;
}

/// `ДА` (group 6: VAT 20 % + the 7.5 % pension-fund charge) is not an excise group: sold on a
/// register not allowed to sell excisable goods, without a code.
#[tokio::test]
async fn the_pension_fund_levy_group_needs_neither_permission_nor_code() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;

    post_ok(&r, &sale("sale-1", vec![line("Паливо", 6, 0, None)])).await;
    post_ok(&r, &take_back("ret-1", vec![line("Паливо", 6, 0, None)])).await;
    assert_eq!((sales(&s).await, returns(&s).await), (1, 1));
    assert!(refusal_rows(&s).await.is_empty());
    assert_clean(&s).await;
}

/// The order of the refusals: `ДБ` (forbidden) before the excise guard; on a sale the permission
/// before the code.
#[tokio::test]
async fn the_forbidden_group_comes_first_then_the_permission_then_the_code() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;

    let (code, _) = refused(
        &r,
        &sale(
            "sale-1",
            vec![line("Пиво", 5, 0, None), line("Пальне", 7, 0, None)],
        ),
    )
    .await;
    assert_eq!(code, "TAX_GROUP_NOT_ALLOWED");
    assert!(
        refusal_rows(&s).await.is_empty(),
        "only the excise refusals are audited"
    );

    let (code, _) = refused(&r, &sale("sale-2", vec![line("Пиво", 5, 0, None)])).await;
    assert_eq!(
        code, "EXCISE_SALE_NOT_ALLOWED",
        "the permission before the code"
    );
}

/// An excise group reached through `tax_group_2` in dual-tax mode is judged like the first:
/// not allowed → refused; allowed without the code → refused; with it → issued.
#[tokio::test]
async fn an_excise_second_group_in_dual_tax_mode_is_judged_too() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;

    let (code, message) = refused(&r, &dual_sale("dual-1", 4, Some(CODE))).await;
    assert_eq!(code, "EXCISE_SALE_NOT_ALLOWED");
    assert!(
        message.contains("tax group 4") && message.contains("ГА"),
        "{message}"
    );

    allow(&s, true).await;
    let (code, _) = refused(&r, &dual_sale("dual-2", 4, None)).await;
    assert_eq!(code, "EXCISE_UKTZED_REQUIRED");
    post_ok(&r, &dual_sale("dual-3", 4, Some(CODE))).await;
    assert_eq!(sales(&s).await, 1);
    assert_clean(&s).await;
}

/// On, then off again: the next sale is refused again. The retry of the sale accepted while the
/// setting was on is answered with its document — the setting is not judged again for a request
/// already recorded.
#[tokio::test]
async fn switched_off_again_a_new_sale_is_refused_but_the_retry_of_an_accepted_one_is_answered() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    allow(&s, true).await;
    let accepted_cmd = sale("sale-1", vec![line("Пиво", 5, 0, Some(CODE))]);
    let accepted = post_ok(&r, &accepted_cmd).await;

    allow(&s, false).await;
    let before = ledger(&s).await;
    let again = post_ok(&r, &accepted_cmd).await;
    assert_eq!(
        again["document_id"], accepted["document_id"],
        "the retry is answered with the accepted sale: {again}"
    );
    let (code, _) = refused(&r, &sale("sale-2", vec![line("Пиво", 5, 0, Some(CODE))])).await;
    assert_eq!(code, "EXCISE_SALE_NOT_ALLOWED");
    assert_eq!(ledger(&s).await, before, "nothing new minted");
    assert_eq!(sales(&s).await, 1);
    assert_clean(&s).await;
}

// ── a listener whose cash program numbers its groups its own way ────────────

/// The listener's cash program calls the register's group `group` `number`.
async fn map(s: &Stand, number: i64, group: i64) {
    add_driver_mapping(s.db(), s.app.db_secure(), DRIVER, number, group, None)
        .await
        .expect("the mapping");
}

/// The `<TX…>` tags of the signed XML of the document an answer names.
async fn signed_tax_tags(s: &Stand, answer: &Value) -> Vec<String> {
    let Some(id) = answer["document_id"].as_str() else {
        return Vec::new();
    };
    let bytes: Vec<u8> = sqlx::query_scalar(
        "SELECT content FROM document_files WHERE lower(hex(document_id)) = ? \
         AND kind = 'PAYLOAD_XML'",
    )
    .bind(id)
    .fetch_one(s.db())
    .await
    .expect("the document's XML");
    let xml = prro::xml::cp1251::decode(&bytes).expect("cp1251 text");
    xml.split('<')
        .filter(|tag| tag.starts_with("TX"))
        .map(|tag| tag.split('>').next().unwrap_or_default().to_string())
        .collect()
}

/// A sale of one line the cash program puts in its group `number`, on a register NOT allowed to
/// sell excisable goods whose listener maps `number` to `group`: `(status, error code)`, and what
/// the signed sale and the shift's signed Z say of the line's tax.
async fn mapped_sale(number: u8, group: i64) -> ((u16, String), String) {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    map(&s, i64::from(number), group).await;
    let (status, v) = post_raw(&r, &sale("sale-1", vec![line("Товар", number, 0, None)])).await;
    let (z_status, z) = post_raw(&r, &command("Z_REPORT", "z-1", totals_only())).await;
    let signed = format!(
        "the sale's tax: {:?}; the Z ({z_status}): {:?}; the sale's answer: {v}",
        signed_tax_tags(&s, &v).await,
        signed_tax_tags(&s, &z).await,
    );
    let code = v["error_code"].as_str().unwrap_or("-").to_string();
    ((status.as_u16(), code), signed)
}

/// The program's 1 is the register's `ГБ` (5): the line is signed and counted in an excise group,
/// so on a register not allowed to sell excisable goods the sale is refused.
#[tokio::test]
async fn a_number_mapped_to_an_excise_group_is_judged_as_that_group() {
    let (answer, signed) = mapped_sale(1, 5).await;
    assert_eq!(answer, (422, "EXCISE_SALE_NOT_ALLOWED".into()), "{signed}");
}

/// The program's 5 is the register's ordinary `А` (1): nothing excisable is sold, so the sale is
/// issued without a permission and without a code.
#[tokio::test]
async fn a_number_mapped_from_an_excise_number_to_an_ordinary_group_is_not_refused() {
    let (answer, signed) = mapped_sale(5, 1).await;
    assert_eq!(answer, (200, "-".into()), "{signed}");
}

/// The program's 1 is the register's forbidden `ДБ` (7): refused.
#[tokio::test]
async fn a_number_mapped_to_the_forbidden_group_is_refused() {
    let (answer, signed) = mapped_sale(1, 7).await;
    assert_eq!(answer, (422, "TAX_GROUP_NOT_ALLOWED".into()), "{signed}");
}

/// The program's 7 is the register's ordinary `А` (1): issued.
#[tokio::test]
async fn a_number_mapped_from_the_forbidden_number_to_an_ordinary_group_is_not_refused() {
    let (answer, signed) = mapped_sale(7, 1).await;
    assert_eq!(answer, (200, "-".into()), "{signed}");
}

/// The ingress and the signer agree on the group of a line, whatever the program's number and the
/// listener's mapping: a register without the permission refuses a sale — and does not warn about
/// it — exactly when the same sale, permitted, is signed with an excise.
#[tokio::test]
async fn the_ingress_and_the_signer_put_a_line_in_the_same_group() {
    // `(the program's number, the register's group it is mapped to)`; `None` — nothing mapped.
    const LINES: [(u8, Option<i64>); 8] = [
        (1, None),
        (4, None),
        (5, None),
        (6, None),
        (1, Some(4)),
        (5, Some(1)),
        (4, Some(6)),
        (9, Some(5)),
    ];
    let mut signed_with_excise = 0;
    for (number, group) in LINES {
        let s = stand_with(false).await;
        let r = ingress(&s);
        open_shift(&r).await;
        if let Some(group) = group {
            map(&s, number.into(), group).await;
        }
        let cmd = |idem| sale(idem, vec![line("Пиво", number, 0, Some(CODE))]);

        let (_, v) = post_raw(&r, &cmd("not-allowed")).await;
        let refused = v["error_code"] == "EXCISE_SALE_NOT_ALLOWED";
        let warned = excise_warnings_of(
            &serde_json::from_value(cmd("not-allowed")).unwrap(),
            &DriverId::new(DRIVER).unwrap(),
            FN,
            s.app.db(),
            s.app.db_secure(),
        )
        .await
        .unwrap()
        .iter()
        .any(|w| w.kind == ExciseWarningKind::ExciseLookingInOrdinaryGroup);

        allow(&s, true).await;
        let answer = post_ok(&r, &cmd("allowed")).await;
        let tags = signed_tax_tags(&s, &answer).await;
        let levy = tags[0].split("DTPR=\"").nth(1).expect("the levy's rate");
        let excise = Levy::of_rate(levy.split('"').next().unwrap()) == Some(Levy::Excise);

        let what = format!("{number} -> {group:?}: {v}; signed {tags:?}");
        assert_eq!((refused, warned), (excise, !excise), "{what}");
        let register_group = group.unwrap_or(number.into());
        assert!(
            tags[0].contains(&format!(" TX=\"{register_group}\"")),
            "{what}"
        );
        signed_with_excise += usize::from(excise);
    }
    assert_eq!(signed_with_excise, 4);
}

/// The console offers the program's numbers under the register's names, and a line rung from it is
/// mapped once.
#[tokio::test]
async fn the_console_sends_the_programs_number_and_it_is_mapped_once() {
    let s = stand().await;
    open_shift(&ingress(&s)).await;
    // Mapped twice, the program's 1 would be the register's 1.
    map(&s, 1, 8).await;
    map(&s, 8, 1).await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(&s.router, get(&format!("/kasa/{FN}/konsol"), Some(&cookie))).await;
    let letter: String =
        sqlx::query_scalar("SELECT letter FROM tax_groups WHERE fn = ? AND tx_num = 8")
            .bind(FN)
            .fetch_one(s.app.db_secure())
            .await
            .unwrap();
    assert!(
        page.body
            .contains(&format!("<option value=\"1\">{letter} — ")),
        "the program's 1 is the register's {letter}"
    );
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let form: Vec<(&str, &str)> = vec![
        ("csrf", csrf.as_str()),
        ("idem", key.as_str()),
        ("cashier", OPENER),
        ("cashier_pin", "2101"),
        ("name_0", "Хліб"),
        ("code_0", "7"),
        ("price_0", "100,00"),
        ("qty_0", "1"),
        ("group_0", "1"),
        ("pay", "1"),
    ];
    let r = send(&s.router, post(&konsol("prodazh"), Some(&cookie), &form)).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let id: String = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents WHERE doc_type = 'SELL'",
    )
    .fetch_one(s.db())
    .await
    .unwrap();
    let tags = signed_tax_tags(&s, &json!({"document_id": id})).await;
    assert!(tags[0].contains(" TX=\"8\""), "{tags:?}");
}

// ── the cash console ────────────────────────────────────────────────────────

/// The console issues through the same ingress core: an excise sale on a register not allowed
/// to sell excisable goods is refused, told in words, and nothing is issued.
#[tokio::test]
async fn the_console_is_refused_the_same_way_and_says_why() {
    let s = stand().await;
    open_shift(&ingress(&s)).await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(&s.router, get(&format!("/kasa/{FN}/konsol"), Some(&cookie))).await;
    assert_eq!(page.status.as_u16(), 200, "{}", visible_text(&page.body));
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let form: Vec<(&str, &str)> = vec![
        ("csrf", csrf.as_str()),
        ("idem", key.as_str()),
        ("cashier", OPENER),
        ("cashier_pin", "2101"),
        ("name_0", "Пиво"),
        ("code_0", "7"),
        ("price_0", "100,00"),
        ("qty_0", "1"),
        ("group_0", "5"),
        ("uktzed_0", CODE),
        ("pay", "1"),
    ];
    let r = send(&s.router, post(&konsol("prodazh"), Some(&cookie), &form)).await;
    assert_eq!(r.status.as_u16(), 422, "{}", visible_text(&r.body));
    let text = visible_text(&r.body);
    assert!(
        text.contains(
            "на касі не дозволено продаж підакцизних товарів (код EXCISE_SALE_NOT_ALLOWED)"
        ),
        "{text}"
    );
    assert_eq!(sales(&s).await, 0);
    assert_eq!(refusal_rows(&s).await.len(), 1);
}

// ── the setting's two entries ───────────────────────────────────────────────

/// The settings page: the section with when it may be turned on, «ні» checked by default, a
/// change with its message and audit row (previous: the default), a form without a choice
/// refused with nothing written.
#[tokio::test]
async fn the_settings_page_shows_and_changes_the_setting_and_audits_it() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(
        &s.router,
        get(&format!("/kasa/{FN}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200);
    assert!(page
        .body
        .contains("<legend>Продаж підакцизних товарів дозволено</legend>"));
    assert!(
        page.body.contains("name=\"allowed\" value=\"no\" checked>"),
        "no row: «ні» is in force"
    );
    let text = visible_text(&page.body);
    assert!(
        text.contains("фіскальний номер цієї каси внесено до ліцензії (Єдиний реєстр ліцензіатів)")
            && text.contains("вино без додавання спирту")
            && text.contains("з 01.01.2027")
            && text.contains("200 % вартості товару, щонайменше 85 мінімальних заробітних плат"),
        "{text}"
    );
    assert!(text.contains("prro admin set-excise-sale"));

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
    assert!(visible_text(&r.body).contains("Продаж підакцизних товарів дозволено (кожен"));
    assert!(r.body.contains("name=\"allowed\" value=\"yes\" checked>"));
    assert_eq!(
        excise_sale_settings::get_stored(s.db(), FN)
            .await
            .unwrap()
            .map(|s| s.allowed),
        Some(true)
    );

    // No choice, or an unknown one: refused, nothing written.
    let r = send(&s.router, post(&action, Some(&cookie), &[("csrf", &csrf)])).await;
    assert_eq!(r.status.as_u16(), 400);
    assert!(visible_text(&r.body).contains("так чи ні"));
    let r = send(
        &s.router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", &csrf), ("allowed", "maybe")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 400);

    let r = send(
        &s.router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", &csrf), ("allowed", "no")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200);
    assert!(visible_text(&r.body).contains("продаж товарів підакцизних груп відхилятиметься"));

    let rows: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT entity_type, entity_id, actor, event_payload_json FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(SETTING_EVENT)
    .fetch_all(s.db())
    .await
    .unwrap();
    assert_eq!(
        rows.len(),
        2,
        "one row per change; the refused forms wrote none"
    );
    assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), ("operator", FN));
    assert_eq!(rows[0].2.as_deref(), Some("admin_ui"));
    let first: Value = serde_json::from_str(&rows[0].3).unwrap();
    assert_eq!(first["fn"], FN);
    assert_eq!(first["allowed"], true);
    assert_eq!(first["previous"]["allowed"], false);
    assert_eq!(first["previous_set"], false, "the previous was the default");
    let second: Value = serde_json::from_str(&rows[1].3).unwrap();
    assert_eq!(second["allowed"], false);
    assert_eq!(second["previous"]["allowed"], true);
    assert_eq!(second["previous_set"], true);
    assert_eq!(
        prro::admin_ui::glossary::audit_event(SETTING_EVENT),
        Some("змінено налаштування продажу підакцизних товарів")
    );
}

/// The service function's refusals: an empty or unknown register writes nothing.
#[tokio::test]
async fn the_setting_refuses_an_unknown_register() {
    let s = stand_with(false).await;
    assert!(matches!(
        set_excise_sale_by(s.db(), "  ", Some(true), None, None).await,
        Err(CfgAdminError::EmptyArgument("fn"))
    ));
    assert!(matches!(
        set_excise_sale_by(s.db(), "4999999999", Some(true), None, None).await,
        Err(CfgAdminError::FiscalNumberNotInConfig(_))
    ));
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM excise_sale_settings")
        .fetch_one(s.db())
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// `prro admin set-excise-sale --config … --fn … --allowed yes|no`: through the config file, the
/// lock taken and released, the same row and audit row as the page (actor: none); a bad value is
/// a usage error (exit 64) before anything is opened.
#[tokio::test]
async fn the_command_line_writes_the_same_row_and_audit_row() {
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

    let bad = run_set_excise_sale(&cfg_path, FN.to_string(), Some("maybe"), None)
        .await
        .expect_err("a bad value");
    assert!(
        matches!(&bad, CfgAdminError::InvalidExciseSale(v) if v == "maybe"),
        "{bad:?}"
    );
    assert_eq!(bad.exit_code(), 64);

    run_set_excise_sale(&cfg_path, FN.to_string(), Some("yes"), None)
        .await
        .expect("set yes");
    // A second run reaches the database again (the lock was released).
    run_set_excise_sale(&cfg_path, FN.to_string(), Some("no"), None)
        .await
        .expect("set no");

    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .expect("reopen");
    assert_eq!(
        excise_sale_settings::get_stored(&pool, FN)
            .await
            .unwrap()
            .map(|s| s.allowed),
        Some(false)
    );
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT entity_type, actor, event_payload_json FROM audit_log WHERE event_type = ? \
         ORDER BY audit_id",
    )
    .bind(SETTING_EVENT)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "operator");
    assert_eq!(rows[0].1, None, "the command line's actor");
    let first: Value = serde_json::from_str(&rows[0].2).unwrap();
    assert_eq!(first["allowed"], true);
    assert_eq!(first["previous_set"], false);
    let last: Value = serde_json::from_str(&rows[1].2).unwrap();
    assert_eq!(last["allowed"], false);
    assert_eq!(last["previous"]["allowed"], true);
    pool.close().await;
}
