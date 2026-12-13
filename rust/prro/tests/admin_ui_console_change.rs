//! Admin web UI, the cash console — «Отримано готівкою» and the change.
//!
//! Through the admin router against the stub tax service and the ONE production write path
//! (`tests/console_stand`):
//! - the sale form offers «Отримано готівкою» when the register has a cash payment form;
//! - empty → the cash leg is the total, as before; filled → the leg is what was handed over,
//!   the write path derives the change (`rm`), and the result shows «Решта» from the answer's
//!   `change_kopecks` (again on a resubmitted form); equal to the total → no change;
//! - less than the total, or not a sum → refused by the page before anything is recorded or
//!   sent, the form keeping its typing and its key;
//! - a non-cash payment form ignores the field: the leg is the total, no change.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text, Resp};
use console_stand::*;

#[allow(clippy::too_many_arguments)]
async fn submit(
    s: &Stand,
    cookie: &str,
    csrf: &str,
    op: &str,
    key: &str,
    cashier: &str,
    pin: &str,
    extra: &[(&str, &str)],
) -> Resp {
    let mut form: Vec<(&str, &str)> = vec![
        ("csrf", csrf),
        ("idem", key),
        ("cashier", cashier),
        ("cashier_pin", pin),
    ];
    form.extend_from_slice(extra);
    send(&s.router, post(&konsol(op), Some(cookie), &form)).await
}

async fn console_page(s: &Stand, cookie: &str) -> Resp {
    let r = send(&s.router, get(&format!("/kasa/{FN}/konsol"), Some(cookie))).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    r
}

/// The HTML of the form that posts to `action`.
fn form_html<'a>(body: &'a str, action: &str) -> &'a str {
    let start = body
        .find(&format!("action=\"{action}\""))
        .unwrap_or_else(|| panic!("no form {action} on the page"));
    let rest = &body[start..];
    &rest[..rest.find("</form>").expect("form end")]
}

/// The value of input `name` of the form that posts to `action`.
fn input_value(body: &str, action: &str, name: &str) -> String {
    let form = form_html(body, action);
    let at = form
        .find(&format!("name=\"{name}\""))
        .unwrap_or_else(|| panic!("no {name} in form {action}"));
    let rest = &form[at..];
    let v = rest.find("value=\"").expect("a value") + "value=\"".len();
    rest[v..v + rest[v..].find('"').unwrap()].to_string()
}

/// The shift opened from the console; the page it answers with.
async fn opened(s: &Stand, cookie: &str, csrf: &str) -> Resp {
    let page = console_page(s, cookie).await;
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");
    let r = submit(s, cookie, csrf, "vidkryty-zminu", &key, OPENER, "2101", &[]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert_eq!(shift_state(s.db()).await, "OPENED");
    r
}

/// Two loaves at 25,50: a total of 51,00.
const BREAD: &[(&str, &str)] = &[
    ("name_0", "Хліб"),
    ("code_0", "101"),
    ("price_0", "25,50"),
    ("qty_0", "2"),
    ("group_0", "1"),
];
const BREAD_TOTAL: i64 = 5_100;

/// The bread sale paid with form `pay`, plus `extra` fields.
fn sale<'a>(pay: &'a str, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut f = BREAD.to_vec();
    f.push(("pay", pay));
    f.extend_from_slice(extra);
    f
}

/// The latest sale in the ledger: its total and its stored payment legs.
async fn last_sale(s: &Stand) -> (Option<i64>, Vec<serde_json::Value>) {
    let (total, payload): (Option<i64>, String) = sqlx::query_as(
        "SELECT total_sum_kop, payload_json FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'SELL' ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
    (total, v["payments"].as_array().cloned().unwrap_or_default())
}

async fn inbox_rows(s: &Stand) -> i64 {
    count(
        s.db(),
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ?",
    )
    .await
}

/// The result block of a console page (empty when there is none).
fn result_block(body: &str) -> &str {
    body.find("id=\"result\"")
        .map(|at| &body[at..at + body[at..].find("</section>").unwrap()])
        .unwrap_or("")
}

/// The sale form offers «Отримано готівкою» (the register has a cash form), empty.
#[tokio::test]
async fn the_sale_form_offers_cash_received() {
    let s = stand().await;
    let (cookie, _) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie).await;
    let form = form_html(&page.body, &konsol("prodazh"));
    assert!(
        form.contains("<label for=\"rcv-sale\">Отримано готівкою, грн</label>"),
        "{form}"
    );
    assert_eq!(input_value(&page.body, &konsol("prodazh"), "received"), "");
    assert!(
        visible_text(&page.body).contains("«Отримано готівкою» — скільки дав покупець"),
        "the field is explained"
    );
    assert!(
        !form_html(&page.body, &konsol("vnesennia")).contains("received"),
        "only the sale form has it"
    );
}

/// Empty (or absent, as from a page drawn before the field existed) → the cash leg is the
/// total, no change stored, none shown.
#[tokio::test]
async fn an_empty_cash_received_pays_the_total_without_change() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let mut page = opened(&s, &cookie, &csrf).await;
    for extra in [&[("received", "")][..], &[("received", "   ")][..], &[][..]] {
        let key = form_field(&page.body, &konsol("prodazh"), "idem");
        let r = submit(
            &s,
            &cookie,
            &csrf,
            "prodazh",
            &key,
            OPENER,
            "2101",
            &sale("1", extra),
        )
        .await;
        assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
        let (total, pays) = last_sale(&s).await;
        assert_eq!(total, Some(BREAD_TOTAL));
        assert_eq!(pays.len(), 1, "{pays:?}");
        assert_eq!(pays[0]["sum_kop"], BREAD_TOTAL, "{extra:?}: {pays:?}");
        assert!(pays[0].get("rm").is_none(), "{extra:?}: {pays:?}");
        assert!(
            !result_block(&r.body).contains("Решта"),
            "{extra:?}: {}",
            result_block(&r.body)
        );
        page = r;
    }
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// 100,00 handed over for 51,00: the cash leg carries 100,00, the write path stores the
/// change 49,00 on it, and the result shows «Решта» 49,00 — from the answer, also when the
/// same form is sent again (nothing new issued).
#[tokio::test]
async fn cash_received_above_the_total_is_the_leg_and_the_change_is_shown() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let form = sale("1", &[("received", "100")]);
    let r = submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", &form).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let (total, pays) = last_sale(&s).await;
    assert_eq!(
        total,
        Some(BREAD_TOTAL),
        "the receipt's total is the goods'"
    );
    assert_eq!(pays.len(), 1, "{pays:?}");
    assert_eq!(pays[0]["sum_kop"], 10_000, "what was handed over: {pays:?}");
    assert_eq!(pays[0]["rm"], 4_900, "the change: {pays:?}");
    let result = result_block(&r.body);
    assert!(
        result.contains("<dt>Решта</dt><dd class=\"num\" id=\"change\">49,00\u{a0}грн</dd>"),
        "{result}"
    );
    assert!(
        result.contains("id=\"total\">51,00\u{a0}грн"),
        "the total is still the total: {result}"
    );

    let sent = s.dps.sent();
    let again = submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", &form).await;
    assert_eq!(again.status.as_u16(), 200, "{}", visible_text(&again.body));
    let result = result_block(&again.body);
    assert!(result.contains("вже було надіслано"), "{result}");
    assert!(
        result.contains("id=\"change\">49,00\u{a0}грн"),
        "the replay states the change too: {result}"
    );
    assert_eq!(s.dps.sent(), sent, "nothing new sent");
    assert_eq!(docs_of(s.db(), "SELL").await, 1);
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// Exactly the total handed over: the leg is the total, no change.
#[tokio::test]
async fn cash_received_equal_to_the_total_gives_no_change() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "prodazh",
        &key,
        OPENER,
        "2101",
        &sale("1", &[("received", "51,00")]),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let (_, pays) = last_sale(&s).await;
    assert_eq!(pays[0]["sum_kop"], BREAD_TOTAL, "{pays:?}");
    assert!(pays[0].get("rm").is_none(), "{pays:?}");
    assert!(!result_block(&r.body).contains("Решта"));
}

/// Less than the total: refused by the page, in words, with the total — nothing in the inbox,
/// nothing sent; the form keeps what was typed and its key. Corrected, the same form issues.
#[tokio::test]
async fn cash_received_below_the_total_is_refused_before_anything_is_sent() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let (inbox, sent) = (inbox_rows(&s).await, s.dps.sent());
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "prodazh",
        &key,
        OPENER,
        "2101",
        &sale("1", &[("received", "50,99")]),
    )
    .await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(
        visible_text(&r.body).contains("Отримано готівкою менше, ніж сума чека (51,00\u{a0}грн)."),
        "{}",
        visible_text(&r.body)
    );
    assert_eq!(inbox_rows(&s).await, inbox, "nothing recorded");
    assert_eq!(s.dps.sent(), sent, "nothing sent");
    assert_eq!(docs_of(s.db(), "SELL").await, 0);
    assert_eq!(form_field(&r.body, &konsol("prodazh"), "idem"), key);
    assert_eq!(
        input_value(&r.body, &konsol("prodazh"), "received"),
        "50,99"
    );

    let r = submit(
        &s,
        &cookie,
        &csrf,
        "prodazh",
        &key,
        OPENER,
        "2101",
        &sale("1", &[("received", "60")]),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let (_, pays) = last_sale(&s).await;
    assert_eq!(pays[0]["sum_kop"], 6_000, "{pays:?}");
    assert_eq!(pays[0]["rm"], 900, "{pays:?}");
}

/// Not a sum (a letter, a sign, three decimals): refused by the page, nothing recorded.
#[tokio::test]
async fn cash_received_that_is_not_a_sum_is_refused() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let inbox = inbox_rows(&s).await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    for bad in ["12,3x", "-100", "100,001", "сто", "1e3"] {
        let r = submit(
            &s,
            &cookie,
            &csrf,
            "prodazh",
            &key,
            OPENER,
            "2101",
            &sale("1", &[("received", bad)]),
        )
        .await;
        assert_eq!(r.status.as_u16(), 400, "{bad}: {}", visible_text(&r.body));
        assert!(
            visible_text(&r.body)
                .contains("Отримано готівкою — сума в гривнях, наприклад 500 або 120,50."),
            "{bad}: {}",
            visible_text(&r.body)
        );
        assert_eq!(inbox_rows(&s).await, inbox, "{bad}");
    }
    assert_eq!(docs_of(s.db(), "SELL").await, 0);
}

/// A non-cash payment form ignores the field (it is not checked, not sent): the card leg is
/// the total, no change. A register with no active cash form is not offered the field.
#[tokio::test]
async fn cash_received_is_ignored_for_a_non_cash_form() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let mut page = opened(&s, &cookie, &csrf).await;
    for typed in ["500", "1", "12,3x"] {
        let key = form_field(&page.body, &konsol("prodazh"), "idem");
        let r = submit(
            &s,
            &cookie,
            &csrf,
            "prodazh",
            &key,
            OPENER,
            "2101",
            &sale("2", &[("received", typed)]),
        )
        .await;
        assert_eq!(r.status.as_u16(), 200, "{typed}: {}", visible_text(&r.body));
        let (_, pays) = last_sale(&s).await;
        assert_eq!(pays.len(), 1, "{pays:?}");
        assert_eq!(pays[0]["type_code"], "1", "a card leg: {pays:?}");
        assert_eq!(pays[0]["sum_kop"], BREAD_TOTAL, "{typed}: {pays:?}");
        assert!(pays[0].get("rm").is_none(), "{typed}: {pays:?}");
        assert!(!result_block(&r.body).contains("Решта"), "{typed}");
        page = r;
    }

    sqlx::query("UPDATE payment_methods SET is_active = 0 WHERE fn = ? AND pay_index = 1")
        .bind(FN)
        .execute(s.app.db_secure())
        .await
        .unwrap();
    let page = console_page(&s, &cookie).await;
    let form = form_html(&page.body, &konsol("prodazh"));
    assert!(!form.contains("name=\"received\""), "{form}");
    assert!(!visible_text(&page.body).contains("Отримано готівкою"));
}
