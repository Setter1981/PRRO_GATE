//! Admin web UI, slice B — the cash console: the decisions the mutation gate found unpinned.
//!
//! Through the admin router against the stub tax service and the ONE production write path
//! (`tests/console_stand`), each test pins what a cashier gets:
//! - service cash in / out issued from the page: the documents, their sums, the cash in the
//!   drawer (X report), a zero sum refused;
//! - a refused form keeps what was typed and ITS key — and no other form on the page carries
//!   that key or that typing;
//! - only an active cashier of this register may issue or change a PIN;
//! - what the forms offer: the cashier / PIN fields, the payment forms, the tax groups with
//!   their own labels, who is a senior cashier, the goods sold recently (and their codes);
//! - a return: never more than was sold, excise goods whole, the sale's payment form
//!   preselected, a refusal before the inbox keeps the return form, a sale with a discount
//!   or two tax groups in a line is not returned from the console;
//! - the register's REST listener is the one whose driver id the console's documents carry.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text, Resp};
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};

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

async fn console_page(s: &Stand, cookie: &str, query: &str) -> Resp {
    let r = send(
        &s.router,
        get(&format!("/kasa/{FN}/konsol{query}"), Some(cookie)),
    )
    .await;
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

/// The HTML of select `name` of the form that posts to `action`.
fn select_html<'a>(body: &'a str, action: &str, name: &str) -> &'a str {
    let form = form_html(body, action);
    let at = form
        .find(&format!("<select name=\"{name}\""))
        .or_else(|| form.find(&format!("name=\"{name}\" required>")))
        .or_else(|| form.find(&format!("name=\"{name}\">")))
        .unwrap_or_else(|| panic!("no select {name} in form {action}"));
    let rest = &form[at..];
    &rest[..rest.find("</select>").expect("select end")]
}

/// The option of select `name` that is preselected, if any.
fn selected(body: &str, action: &str, name: &str) -> Option<String> {
    let select = select_html(body, action, name);
    let at = select.find(" selected>")?;
    let v = select[..at].rfind("value=\"")? + "value=\"".len();
    Some(select[v..v + select[v..].find('"').unwrap()].to_string())
}

/// The option values of select `name`, with their visible labels.
fn options(body: &str, action: &str, name: &str) -> Vec<(String, String)> {
    select_html(body, action, name)
        .split("<option value=\"")
        .skip(1)
        .map(|o| {
            let value = o[..o.find('"').unwrap()].to_string();
            let label = o[o.find('>').unwrap() + 1..o.find("</option>").unwrap()].to_string();
            (value, label)
        })
        .collect()
}

async fn open_shift(s: &Stand, cookie: &str, csrf: &str, page: &Resp) -> Resp {
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");
    let r = submit(s, cookie, csrf, "vidkryty-zminu", &key, OPENER, "2101", &[]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert_eq!(shift_state(s.db()).await, "OPENED");
    r
}

/// (doc_type, sum, signer) of every document of the register, in order — the sum of a
/// receipt is its total, of a service cash movement the amount the converted payload carries
/// (`total_sum_kop` stays NULL for those).
async fn ledger(s: &Stand) -> Vec<(String, Option<i64>, Option<String>)> {
    sqlx::query_as(
        "SELECT doc_type, COALESCE(total_sum_kop, json_extract(payload_json, '$.amount_kop')), \
         signed_by_cashier_id FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

async fn inbox_rows(s: &Stand) -> i64 {
    count(
        s.db(),
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ?",
    )
    .await
}

const SALE: &[(&str, &str)] = &[
    ("name_0", "Хліб"),
    ("code_0", "101"),
    ("price_0", "25,50"),
    ("qty_0", "2"),
    ("group_0", "1"),
    ("name_1", "Горілка"),
    ("code_1", "102"),
    ("price_1", "199,99"),
    ("qty_1", "2"),
    ("group_1", "1"),
    ("uktzed_1", "2208208400"),
    ("stamps_1", "ABCD000001 ABCD000002"),
];

/// A sale by the point-of-sale program (the way 1C sends it), its fiscal number.
async fn sale_from_1c(s: &Stand, key: &str, payload: serde_json::Value) -> String {
    let cmd: CanonicalCommand = serde_json::from_value(serde_json::json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": "SELL",
        "idempotency_key": key,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    }))
    .expect("the 1C wire command");
    let resp = handle_command(
        &cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    assert!(matches!(resp.body, IngressBody::Success(_)), "1C: {resp:?}");
    sqlx::query_scalar(
        "SELECT server_fiscal_no FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'SELL' ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap()
}

/// Gap of slice B (bd PRRO_GATE-on2): service cash in and out from the page — the documents,
/// their sums, the cash in the drawer; a zero sum is refused; the X report lists the payment
/// forms of the shift.
#[tokio::test]
async fn service_cash_in_and_out_from_the_console() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let r = open_shift(&s, &cookie, &csrf, &page).await;

    // ── service cash in by the senior cashier in the opener's shift: refused, nothing written
    //    (operator decision 2026-12-13, E39 — service cash is the opener's alone) ──
    let before = ledger(&s).await;
    let key = form_field(&r.body, &konsol("vnesennia"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vnesennia",
        &key,
        SENIOR,
        "2101",
        &[("amount", "500")],
    )
    .await;
    assert_eq!(r.status.as_u16(), 422, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body)
        .contains("Внесення не проведено: у зміні підписує лише касир, що її відкрив"));
    assert_eq!(
        ledger(&s).await,
        before,
        "the refused deposit writes nothing"
    );

    // ── service cash in, 500 грн, by the opener ──
    let key = form_field(&r.body, &konsol("vnesennia"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vnesennia",
        &key,
        OPENER,
        "2101",
        &[("amount", "500")],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let shown = visible_text(&r.body);
    assert!(shown.contains("Видано: службове внесення"), "{shown}");
    assert!(
        !shown.contains("вже було надіслано"),
        "a form sent once is not a repeat: {shown}"
    );
    let first_audit: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE entity_id = ? \
         AND event_type = 'ADMIN_UI_CONSOLE_COMMAND' AND event_payload_json LIKE '%vnesennia%' \
         AND event_payload_json LIKE '%\"outcome\":\"OK\"%'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert!(
        first_audit.contains("\"repeated_form\":false"),
        "{first_audit}"
    );
    // The senior's refused form preselected the senior; the opener's issued one, the opener.
    assert_eq!(
        selected(&r.body, &konsol("vydacha"), "cashier").as_deref(),
        Some(OPENER),
        "the next form is preselected for the cashier who just issued"
    );

    // ── service cash out, 120,50 грн, by the opener ──
    let key = form_field(&r.body, &konsol("vydacha"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vydacha",
        &key,
        OPENER,
        "2101",
        &[("amount", "120,50")],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));

    // ── a zero sum: refused, nothing written ──
    let before = ledger(&s).await;
    let key = form_field(&r.body, &konsol("vnesennia"), "idem");
    let zero = submit(
        &s,
        &cookie,
        &csrf,
        "vnesennia",
        &key,
        OPENER,
        "2101",
        &[("amount", "0")],
    )
    .await;
    assert_eq!(zero.status.as_u16(), 400, "{}", visible_text(&zero.body));
    assert!(visible_text(&zero.body).contains("Сума — у гривнях, наприклад 500 або 120,50."));
    assert_eq!(ledger(&s).await, before, "a zero sum writes nothing");

    // ── a cash sale, then the X report ──
    let key = form_field(&zero.body, &konsol("prodazh"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "prodazh",
        &key,
        OPENER,
        "2101",
        &[
            ("name_0", "Хліб"),
            ("code_0", "101"),
            ("price_0", "25,50"),
            ("group_0", "1"),
            ("pay", "1"),
        ],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));

    let docs = ledger(&s).await;
    let kinds: Vec<(&str, Option<i64>, Option<&str>)> = docs
        .iter()
        .map(|(t, sum, who)| (t.as_str(), *sum, who.as_deref()))
        .collect();
    assert_eq!(
        kinds[1..],
        [
            ("SERVICE_IN", Some(50_000), Some(OPENER)),
            ("SERVICE_OUT", Some(12_050), Some(OPENER)),
            ("SELL", Some(2_550), Some(OPENER)),
        ],
        "{kinds:?}"
    );

    let key = form_field(&r.body, &konsol("x-zvit"), "idem");
    let x = submit(&s, &cookie, &csrf, "x-zvit", &key, OPENER, "2101", &[]).await;
    assert_eq!(x.status.as_u16(), 200, "{}", visible_text(&x.body));
    let shown = visible_text(&x.body);
    let cash = shown
        .split("Готівка в касі")
        .nth(1)
        .expect("the cash line")
        .to_string();
    assert!(
        cash.trim_start().starts_with("405,00\u{a0}грн"),
        "500 in − 120,50 out + 25,50 sold: {shown}"
    );
    assert!(
        shown.contains("Форма оплати") && shown.contains("Отримано"),
        "the payment forms of the shift: {shown}"
    );
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// A form refused before the inbox comes back with what was typed and ITS key; every other
/// form on the page has its own fresh key and none of that typing. Corrected, it issues.
#[tokio::test]
async fn a_refused_form_keeps_its_typing_and_its_key_only() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let r = open_shift(&s, &cookie, &csrf, &page).await;

    let key = form_field(&r.body, &konsol("vnesennia"), "idem");
    let refused = submit(
        &s,
        &cookie,
        &csrf,
        "vnesennia",
        &key,
        OPENER,
        "2101",
        &[("amount", "12,3x")],
    )
    .await;
    assert_eq!(
        refused.status.as_u16(),
        400,
        "{}",
        visible_text(&refused.body)
    );
    let b = &refused.body;
    assert_eq!(form_field(b, &konsol("vnesennia"), "idem"), key, "its key");
    assert_eq!(input_value(b, &konsol("vnesennia"), "amount"), "12,3x");
    assert_eq!(
        input_value(b, &konsol("vydacha"), "amount"),
        "",
        "the other service form is empty"
    );
    for other in ["vydacha", "vidkryty-zminu", "prodazh", "x-zvit", "z-zvit"] {
        assert_ne!(
            form_field(b, &konsol(other), "idem"),
            key,
            "{other} must not carry the refused form's key"
        );
    }

    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vnesennia",
        &key,
        OPENER,
        "2101",
        &[("amount", "12,30")],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert_eq!(docs_of(s.db(), "SERVICE_IN").await, 1);

    // A payment form the register does not have: refused by the page, nothing recorded.
    let inbox = inbox_rows(&s).await;
    let key = form_field(&r.body, &konsol("prodazh"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "prodazh",
        &key,
        OPENER,
        "2101",
        &[
            ("name_0", "Хліб"),
            ("code_0", "101"),
            ("price_0", "25,50"),
            ("group_0", "1"),
            ("pay", "99"),
        ],
    )
    .await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains("Оберіть форму оплати."));
    assert_eq!(inbox_rows(&s).await, inbox);
}

/// Only an active cashier of this register: anyone else is refused before the PIN and the
/// inbox — for a document and for a PIN change.
#[tokio::test]
async fn only_an_active_cashier_of_the_register() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");

    // A cashier the register does not have (the factory PIN works for anyone not yet set).
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vidkryty-zminu",
        &key,
        "9999999999",
        "2101",
        &[],
    )
    .await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains("Оберіть касира цієї каси."));
    assert_eq!(inbox_rows(&s).await, 0);

    // A cashier taken off the register.
    sqlx::query("UPDATE operators SET is_active = 0 WHERE operator_id = ?")
        .bind(PLAIN)
        .execute(s.app.db_secure())
        .await
        .unwrap();
    let page = console_page(&s, &cookie, "").await;
    let offered: Vec<String> = options(&page.body, &konsol("vidkryty-zminu"), "cashier")
        .into_iter()
        .map(|(v, _)| v)
        .collect();
    assert_eq!(offered, vec![OPENER.to_string(), SENIOR.to_string()]);
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vidkryty-zminu",
        &key,
        PLAIN,
        "2101",
        &[],
    )
    .await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains("Оберіть касира цієї каси."));
    assert_eq!(inbox_rows(&s).await, 0);
    assert_eq!(shift_state(s.db()).await, "CLOSED");

    // A PIN change for someone not of the register: refused, no PIN stored for them.
    let r = send(
        &s.router,
        post(
            &konsol("pin-kasyra"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("cashier", "9999999999"),
                ("current", "2101"),
                ("new", "4321"),
                ("confirm", "4321"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains("Оберіть касира цієї каси."));
    let stored: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ui_credentials WHERE subject_id = '9999999999'")
            .fetch_one(s.app.db_secure())
            .await
            .unwrap();
    assert_eq!(stored, 0);

    // A PIN change refused for a cashier of the register: 400, that cashier still chosen.
    let r = send(
        &s.router,
        post(
            &konsol("pin-kasyra"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("cashier", SENIOR),
                ("current", "2101"),
                ("new", "4321"),
                ("confirm", "4322"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains("Новий PIN і повтор не збігаються."));
    assert_eq!(
        selected(&r.body, &konsol("pin-kasyra"), "cashier").as_deref(),
        Some(SENIOR)
    );
}

/// What the forms offer: the cashier and PIN fields, the payment forms, the tax groups under
/// their own labels, who is senior; after a sale, its goods — and a good typed again without
/// a code gets the code it was sold under.
#[tokio::test]
async fn the_forms_offer_what_the_register_has() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let sale = konsol("prodazh");
    let b = &page.body;

    let cashiers = options(b, &sale, "cashier");
    assert_eq!(
        cashiers.iter().map(|(v, _)| v.as_str()).collect::<Vec<_>>(),
        [OPENER, PLAIN, SENIOR]
    );
    let senior: Vec<&str> = cashiers
        .iter()
        .filter(|(_, l)| l.contains("старший касир"))
        .map(|(v, _)| v.as_str())
        .collect();
    assert_eq!(senior, [SENIOR], "only the senior cashier is marked senior");
    assert!(form_html(b, &sale).contains("name=\"cashier_pin\" type=\"password\""));

    let pays = options(b, &sale, "pay");
    assert!(
        pays.iter()
            .any(|(v, l)| v == "1" && l.contains("(готівка)")),
        "{pays:?}"
    );
    assert!(
        pays.iter()
            .any(|(v, l)| v == "2" && l.contains("(безготівкова)")),
        "{pays:?}"
    );

    let groups = options(b, &sale, "group_0");
    for (v, label) in [
        ("1", "А — ПДВ 20%"),
        ("2", "Б — ПДВ 0%"),
        ("3", "В — ПДВ 7%"),
    ] {
        assert!(
            groups.iter().any(|(gv, gl)| gv == v && gl == label),
            "group {v} as {label:?}: {groups:?}"
        );
    }
    assert!(
        !visible_text(b).contains("Нещодавні товари"),
        "no sale yet, nothing recent"
    );

    // ── a sale; then the same good typed again without its code ──
    let r = open_shift(&s, &cookie, &csrf, &page).await;
    let key = form_field(&r.body, &sale, "idem");
    let mut form = SALE.to_vec();
    form.push(("pay", "1"));
    let r = submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", &form).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let page = console_page(&s, &cookie, "").await;
    let shown = visible_text(&page.body);
    let recent = shown
        .split("Нещодавні товари")
        .nth(1)
        .expect("the recent goods")
        .to_string();
    assert!(
        recent.contains("Хліб") && recent.contains("101"),
        "{recent}"
    );
    assert!(
        recent.contains("Горілка") && recent.contains("102"),
        "{recent}"
    );
    assert!(
        page.body.contains(
            "<datalist id=\"recent-goods\"><option value=\"Хліб\"><option value=\"Горілка\">"
        ),
        "the names offered while typing"
    );

    let key = form_field(&page.body, &sale, "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "prodazh",
        &key,
        OPENER,
        "2101",
        &[
            ("name_0", "Горілка"),
            ("price_0", "199,99"),
            ("group_0", "1"),
            ("pay", "1"),
        ],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'SELL' ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert!(
        payload.contains("\"code\":\"102\""),
        "the code it was sold under: {payload}"
    );
}

/// A return by the sale's number: the sale's payment form preselected; never more than was
/// sold; excise goods whole (on a register that sells by whole bottles only — the ingress's rule,
/// migration 054; `excise_stamps.rs` has the register selling by the portion); a refusal before
/// the inbox (no cash for a cash refund) keeps the return form and its key; corrected, the whole
/// sale is returned.
#[tokio::test]
async fn a_return_follows_its_sale() {
    let s = stand().await;
    prro::admin_w4_z0::set_excise_sale_by(s.db(), FN, None, Some(true), None)
        .await
        .expect("sale by whole bottles only");
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let r = open_shift(&s, &cookie, &csrf, &page).await;

    // A card sale: no cash in the drawer.
    let key = form_field(&r.body, &konsol("prodazh"), "idem");
    let mut form = SALE.to_vec();
    form.push(("pay", "2"));
    let r = submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", &form).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let sfn: String = sqlx::query_scalar(
        "SELECT server_fiscal_no FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'SELL'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();

    let ret = konsol("povernennia");
    let page = console_page(&s, &cookie, &format!("?chek={sfn}")).await;
    assert_eq!(
        selected(&page.body, &ret, "pay").as_deref(),
        Some("2"),
        "the sale's own payment form"
    );
    let key = form_field(&page.body, &ret, "idem");
    let returning = |rq0: &str, rq1: &str, pay: &str| -> Vec<(String, String)> {
        [
            ("chek", sfn.as_str()),
            ("rqty_0", rq0),
            ("rqty_1", rq1),
            ("pay", pay),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    };
    let (s, cookie, csrf, key) = (&s, cookie.as_str(), csrf.as_str(), key.as_str());
    let post_return = |fields: Vec<(String, String)>| async move {
        let extra: Vec<(&str, &str)> = fields
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        submit(s, cookie, csrf, "povernennia", key, OPENER, "2101", &extra).await
    };

    // More than was sold.
    let r = post_return(returning("3", "", "2")).await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(
        visible_text(&r.body).contains("Рядок 1: повернути можна не більше, ніж продано (2)."),
        "{}",
        visible_text(&r.body)
    );
    assert_eq!(
        form_field(&r.body, &ret, "idem"),
        key,
        "the return form is drawn again, its key kept"
    );

    // Part of an excise good: it carries the line's two stamps for one unit — refused before the
    // inbox, the form and its key kept.
    let r = post_return(returning("", "1", "2")).await;
    assert_eq!(r.status.as_u16(), 422, "{}", visible_text(&r.body));
    assert!(
        visible_text(&r.body).contains(
            "акцизних марок не стільки, скільки пляшок (на дробову кількість — одна марка) (код \
             EXCISE_STAMP_COUNT_MISMATCH)"
        ),
        "{}",
        visible_text(&r.body)
    );
    assert_eq!(form_field(&r.body, &ret, "idem"), key);

    // A cash refund with no cash in the drawer: the write path refuses before the inbox.
    let r = post_return(returning("2", "2", "1")).await;
    assert_eq!(r.status.as_u16(), 422, "{}", visible_text(&r.body));
    assert!(
        visible_text(&r.body).contains("CASH_INSUFFICIENT"),
        "{}",
        visible_text(&r.body)
    );
    assert_eq!(
        form_field(&r.body, &ret, "idem"),
        key,
        "nothing recorded: the return form is drawn again with its key"
    );
    assert_eq!(docs_of(s.db(), "RETURN").await, 0);

    // The whole sale back to the card.
    let r = post_return(returning("2", "2", "2")).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let total: Option<i64> = sqlx::query_scalar(
        "SELECT total_sum_kop FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'RETURN' AND state = 'ACK'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(total, Some(45_098));
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// A sale the console cannot return faithfully — a discount in it, or two tax groups in a
/// line — is shown with the reason, without a return form, and a posted return is refused.
#[tokio::test]
async fn a_sale_with_a_discount_or_two_tax_groups_is_not_returned_here() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    open_shift(&s, &cookie, &csrf, &page).await;

    let discounted = sale_from_1c(
        &s,
        "1c-discount",
        serde_json::json!({
            "direction": "SALE",
            "goods": [{"name": "Хліб", "quantity_milli": 2000, "price_kopecks": 2550,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101,
                       "discount": {"direction": "DISCOUNT", "name": "Знижка",
                                    "amount_kopecks": 100}}],
            "payments": [{"type": "CASH", "amount_kopecks": 5000}],
            "totals": {"sale_kopecks": 5000, "return_kopecks": 0}
        }),
    )
    .await;
    // The beer's second group (4, `ГА`) is an excise group: the register may sell excisable
    // goods and the line carries its УКТ ЗЕД code (migration 054).
    prro::admin_w4_z0::set_excise_sale_by(s.db(), FN, Some(true), None, None)
        .await
        .expect("excise sale allowed");
    let dual = sale_from_1c(
        &s,
        "1c-dual",
        serde_json::json!({
            "direction": "SALE",
            "goods": [{"name": "Пиво", "quantity_milli": 1000, "price_kopecks": 5000,
                       "tax_group_1": 1, "tax_group_2": 4, "article_code": 103,
                       "uktzed": "2203001000"}],
            "dual_tax_mode": {"tax_group_1": 1, "tax_group_2": 4},
            "payments": [{"type": "CASH", "amount_kopecks": 5000}],
            "totals": {"sale_kopecks": 5000, "return_kopecks": 0}
        }),
    )
    .await;

    for (sfn, reason) in [
        (
            &discounted,
            "Чек зі знижкою чи націнкою консоль не повертає",
        ),
        (
            &dual,
            "Чек із двома податковими групами в рядку консоль не повертає",
        ),
    ] {
        let page = console_page(&s, &cookie, &format!("?chek={sfn}")).await;
        assert!(visible_text(&page.body).contains(reason), "{sfn}");
        assert!(
            !page
                .body
                .contains(&format!("action=\"{}\"", konsol("povernennia"))),
            "no return form for {sfn}"
        );
        let key = form_field(&page.body, &konsol("prodazh"), "idem");
        let r = submit(
            &s,
            &cookie,
            &csrf,
            "povernennia",
            &key,
            OPENER,
            "2101",
            &[("chek", sfn), ("rqty_0", "1"), ("pay", "1")],
        )
        .await;
        assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
        assert!(visible_text(&r.body).contains(reason));
    }
    assert_eq!(docs_of(s.db(), "RETURN").await, 0);
}

/// The console's documents carry the driver id of the register's REST listener — not of
/// another listener of the register, not of another register's REST listener.
#[tokio::test]
async fn the_console_goes_as_the_registers_rest_listener() {
    let s = stand_full(
        true,
        r#"
[[listeners]]
type = "maria304_tcp"
port = 18556
driver_id = "pos-maria"
fn = "4000000055"

[[listeners]]
type = "rest_http"
port = 18557
driver_id = "pos-other-register"
fn = "4000000066"
"#,
    )
    .await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    open_shift(&s, &cookie, &csrf, &page).await;
    let driver: Option<String> = sqlx::query_scalar(
        "SELECT driver_id FROM ingress_inbox WHERE fiscal_number = ? \
         AND operation_type = 'SHIFT_OPEN'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(driver.as_deref(), Some(DRIVER));
}
