//! Admin web UI, the cash console — an item's barcode («Штрихкод»).
//!
//! Through the admin router against the stub tax service and the ONE production write path
//! (`tests/console_stand`):
//! - every line of the sale form offers «Штрихкод»; typed → the line's `barcode`, as typed
//!   (trimmed), stored and printed «ШК …»; two lines keep their own;
//! - left empty → the request is byte for byte the one 1C sends without a barcode;
//! - the page refuses no barcode (the write path has no rule for it) — but a line with only a
//!   barcode is refused for its missing name, not dropped;
//! - «Нещодавні товари» lists the barcode a good was sold with;
//! - a return by the sale's number carries the sale line's barcode.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text, Resp};
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::print_view::{document_view, register_print, Selector};
use prro_print::{layout, render_text, Width};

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

/// The shift opened from the console; the page it answers with.
async fn opened(s: &Stand, cookie: &str, csrf: &str) -> Resp {
    let page = console_page(s, cookie, "").await;
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");
    let r = submit(s, cookie, csrf, "vidkryty-zminu", &key, OPENER, "2101", &[]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    r
}

/// A sale from the console's form on `page`, which must issue.
async fn sell(s: &Stand, cookie: &str, csrf: &str, page: &Resp, form: &[(&str, &str)]) -> Resp {
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let r = submit(s, cookie, csrf, "prodazh", &key, OPENER, "2101", form).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    r
}

/// The stored (converted) payload of the latest document of `doc_type`.
async fn last_payload(s: &Stand, doc_type: &str) -> serde_json::Value {
    let p: String = sqlx::query_scalar(
        "SELECT payload_json FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ? \
         ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_one(s.db())
    .await
    .unwrap();
    serde_json::from_str(&p).unwrap()
}

/// The `barcode` of every item of a stored payload (`None` when absent).
fn barcodes(payload: &serde_json::Value) -> Vec<Option<String>> {
    payload["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|it| {
            it.get("barcode")
                .and_then(|b| b.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// Two loaves at 25,50 with tax group 1, paid in cash.
const BREAD: &[(&str, &str)] = &[
    ("name_0", "Хліб"),
    ("code_0", "101"),
    ("price_0", "25,50"),
    ("qty_0", "2"),
    ("group_0", "1"),
    ("pay", "1"),
];

/// Every line of the sale form has an empty «Штрихкод»; no other form has one.
#[tokio::test]
async fn the_sale_form_offers_a_barcode_on_every_line() {
    let s = stand().await;
    let (cookie, _) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let sale = konsol("prodazh");
    assert!(
        form_html(&page.body, &sale).contains("<th>УКТЗЕД</th><th>Штрихкод</th>"),
        "the column, beside УКТЗЕД"
    );
    // The form's six lines (`console::SALE_LINES`).
    for i in 0..6 {
        assert_eq!(input_value(&page.body, &sale, &format!("barcode_{i}")), "");
    }
    assert!(!form_html(&page.body, &sale).contains("name=\"barcode_6\""));
    for other in ["vidkryty-zminu", "vnesennia", "vydacha", "x-zvit", "z-zvit"] {
        assert!(!form_html(&page.body, &konsol(other)).contains("barcode"));
    }
}

/// Two lines with their own barcodes and one without: each stored item carries its own, the
/// receipt prints «ШК …» for the two, nothing for the third.
#[tokio::test]
async fn typed_barcodes_go_with_their_lines_and_are_printed() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let mut form = BREAD.to_vec();
    form.extend_from_slice(&[
        ("barcode_0", "4820000000017"),
        ("name_1", "Молоко"),
        ("code_1", "102"),
        ("price_1", "40"),
        ("group_1", "1"),
        ("barcode_1", "4820000000024"),
        ("name_2", "Яблука"),
        ("code_2", "103"),
        ("price_2", "30"),
        ("group_2", "1"),
    ]);
    sell(&s, &cookie, &csrf, &page, &form).await;
    let payload = last_payload(&s, "SELL").await;
    assert_eq!(
        barcodes(&payload),
        vec![
            Some("4820000000017".to_string()),
            Some("4820000000024".to_string()),
            None
        ],
        "{payload}"
    );

    let doc = document_view(s.db(), s.app.db_secure(), FN, &Selector::LastReceipt)
        .await
        .expect("the sale's print view");
    let profile = register_print(s.db(), FN).await.expect("profile").profile;
    let items = layout(&doc, &profile, &Default::default()).expect("layout");
    let printed: Vec<String> = render_text(&items, Width::new(40).unwrap())
        .iter()
        .map(|l| l.trim_end().to_string())
        .filter(|l| l.starts_with("ШК"))
        .collect();
    assert_eq!(printed, vec!["ШК 4820000000017", "ШК 4820000000024"]);
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// The page checks nothing in a barcode (the write path has no rule for it): letters, a dash
/// and an inner space go as typed, only the ends trimmed.
#[tokio::test]
async fn a_barcode_goes_as_typed() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let mut form = BREAD.to_vec();
    form.push(("barcode_0", "  AB-12 34x  "));
    sell(&s, &cookie, &csrf, &page, &form).await;
    assert_eq!(
        barcodes(&last_payload(&s, "SELL").await),
        vec![Some("AB-12 34x".to_string())]
    );
}

/// A line with only a barcode typed is not dropped: it is refused for its missing name, before
/// anything is recorded, and the form keeps the barcode.
#[tokio::test]
async fn a_line_with_only_a_barcode_is_refused_for_its_name() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let inbox = count(
        s.db(),
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ?",
    )
    .await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let mut form = BREAD.to_vec();
    form.push(("barcode_1", "4820000000024"));
    let r = submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", &form).await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(
        visible_text(&r.body).contains("Рядок 2: назва товару — від 1 до 128 знаків."),
        "{}",
        visible_text(&r.body)
    );
    let after = count(
        s.db(),
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ?",
    )
    .await;
    assert_eq!(after, inbox, "nothing recorded");
    assert_eq!(docs_of(s.db(), "SELL").await, 0);
    assert_eq!(
        input_value(&r.body, &konsol("prodazh"), "barcode_1"),
        "4820000000024"
    );
}

type InboxRow = (String, String, Option<String>, Vec<u8>, String);

async fn sell_inbox(s: &Stand) -> Vec<InboxRow> {
    sqlx::query_as(
        "SELECT protocol, operation_type, driver_id, payload_sha256_canonical, payload_json \
         FROM ingress_inbox WHERE fiscal_number = ? AND operation_type = 'SELL' \
         ORDER BY idempotency_key",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

/// Barcode fields left empty (or blank): the console's request is byte for byte the one 1C
/// sends for the same sale without a barcode — inbox payload and its hash, the stored
/// document's payload and its hash.
#[tokio::test]
async fn empty_barcodes_leave_the_request_as_it_was() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let mut form = BREAD.to_vec();
    form.extend_from_slice(&[("barcode_0", ""), ("barcode_1", "   ")]);
    sell(&s, &cookie, &csrf, &page, &form).await;

    let from_1c: CanonicalCommand = serde_json::from_value(serde_json::json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": "SELL",
        "idempotency_key": "1c-bread",
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": {
            "direction": "SALE",
            "goods": [{"name": "Хліб", "quantity_milli": 2000, "price_kopecks": 2550,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
            "payments": [{"type": "CASH", "amount_kopecks": 5100}],
            "totals": {"sale_kopecks": 5100, "return_kopecks": 0}
        }
    }))
    .unwrap();
    let resp = handle_command(
        &from_1c,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    assert!(matches!(resp.body, IngressBody::Success(_)), "{resp:?}");

    let inbox = sell_inbox(&s).await;
    assert_eq!(inbox.len(), 2);
    assert_eq!(inbox[0], inbox[1], "the console's request is 1C's");
    assert!(!inbox[0].4.contains("barcode"), "{}", inbox[0].4);
    let docs: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT payload_json, payload_sha256_canonical FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'SELL' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap();
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0], docs[1], "and so is the stored document");
}

/// «Нещодавні товари» lists the barcode each good was sold with (none → an empty cell).
#[tokio::test]
async fn recent_goods_show_the_barcode_they_were_sold_with() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let mut form = BREAD.to_vec();
    form.extend_from_slice(&[
        ("barcode_0", "4820000000017"),
        ("name_1", "Молоко"),
        ("code_1", "102"),
        ("price_1", "40"),
        ("group_1", "1"),
    ]);
    sell(&s, &cookie, &csrf, &page, &form).await;
    let page = console_page(&s, &cookie, "").await;
    let at = page
        .body
        .find("<h2>Нещодавні товари</h2>")
        .expect("recent goods");
    let table = &page.body[at..at + page.body[at..].find("</table>").unwrap()];
    assert!(
        table.contains("<th>УКТЗЕД</th><th>Штрихкод</th></tr>"),
        "{table}"
    );
    let row = |name: &str| -> String {
        let at = table.find(&format!("<tr><td>{name}</td>")).expect(name);
        table[at..at + table[at..].find("</tr>").unwrap()].to_string()
    };
    assert!(
        row("Хліб").ends_with("<td class=\"mono\"></td><td class=\"mono\">4820000000017</td>"),
        "{}",
        row("Хліб")
    );
    assert!(
        row("Молоко").ends_with("<td class=\"mono\"></td><td class=\"mono\"></td>"),
        "{}",
        row("Молоко")
    );
}

/// A return by the sale's number: the line is the sale's own — with its barcode.
#[tokio::test]
async fn a_return_of_a_sale_with_a_barcode_carries_it() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = opened(&s, &cookie, &csrf).await;
    let mut form = BREAD.to_vec();
    form.push(("barcode_0", "4820000000017"));
    sell(&s, &cookie, &csrf, &page, &form).await;
    let sfn: String = sqlx::query_scalar(
        "SELECT server_fiscal_no FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'SELL'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    let page = console_page(&s, &cookie, &format!("?chek={sfn}")).await;
    let key = form_field(&page.body, &konsol("povernennia"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "povernennia",
        &key,
        OPENER,
        "2101",
        &[("chek", &sfn), ("rqty_0", "1"), ("pay", "1")],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert_eq!(docs_of(s.db(), "RETURN").await, 1);
    assert_eq!(
        barcodes(&last_payload(&s, "RETURN").await),
        vec![Some("4820000000017".to_string())]
    );
    prro::db::invariant_scan::assert_clean(s.db()).await;
}
