//! Admin web UI, slice B — the cash console ("Каса-консоль").
//!
//! Pinned here, through the admin router against a stub tax service and the ONE production
//! write path:
//! - a whole shift from the console: open → a sale with two lines (one with УКТЗЕД and excise
//!   stamps) → X → a return by the sale's fiscal number → Z, where a plain cashier is refused
//!   and a senior cashier closes it;
//! - the console's sale is, in the ledger, EXACTLY what the same sale sent by 1C through the
//!   ingress core produces (inbox row and fiscal document: payload, its hash, total, cashier,
//!   driver, protocol);
//! - a resubmitted form issues nothing new (the form's own idempotency key);
//! - a wrong cashier PIN, no session, a bad CSRF token or a foreign Origin write nothing;
//! - a cashier changes their own PIN; only the new one opens the console afterwards.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, post_with, send, visible_text, Resp};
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
    ("pay", "1"),
];
/// 2 × 25,50 + 2 × 199,99.
const SALE_TOTAL: i64 = 45_098;
/// Paid in cash: rounded to 451,00.
const SALE_ROUNDING: i64 = 2;

/// The same sale as the point-of-sale program sends it.
fn sale_from_1c(key: &str) -> CanonicalCommand {
    serde_json::from_value(serde_json::json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": "SELL",
        "idempotency_key": key,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": {
            "direction": "SALE",
            "goods": [
                {"name": "Хліб", "quantity_milli": 2000, "price_kopecks": 2550,
                 "tax_group_1": 1, "tax_group_2": 0, "article_code": 101},
                {"name": "Горілка", "uktzed": "2208208400", "quantity_milli": 2000,
                 "price_kopecks": 19999, "tax_group_1": 1, "tax_group_2": 0,
                 "article_code": 102, "excise_stamps": ["ABCD000001", "ABCD000002"]}
            ],
            "payments": [{"type": "CASH", "amount_kopecks": SALE_TOTAL + SALE_ROUNDING}],
            "totals": {"sale_kopecks": SALE_TOTAL, "return_kopecks": 0},
            "cash_rounding_kopecks": SALE_ROUNDING
        }
    }))
    .expect("the 1C wire command")
}

type DocRow = (String, Vec<u8>, Option<i64>, String, Option<String>, String);
type InboxRow = (
    String,
    String,
    Option<String>,
    Vec<u8>,
    Option<String>,
    String,
);

async fn sell_docs(s: &Stand) -> Vec<DocRow> {
    sqlx::query_as(
        "SELECT payload_json, payload_sha256_canonical, total_sum_kop, doc_type, \
         signed_by_cashier_id, state FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'SELL' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

async fn sell_inbox(s: &Stand) -> Vec<InboxRow> {
    sqlx::query_as(
        "SELECT protocol, operation_type, driver_id, payload_sha256_canonical, \
         signed_by_cashier_id, payload_json FROM ingress_inbox \
         WHERE fiscal_number = ? AND operation_type = 'SELL' ORDER BY idempotency_key",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

/// The whole shift from the console, compared with 1C on the way.
#[tokio::test]
async fn a_shift_from_the_console_goes_the_way_of_1c() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    assert!(
        visible_text(&page.body).contains("заводський PIN касира (2101) ще діє"),
        "every cashier is on the factory PIN"
    );

    // ── open the shift ──
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vidkryty-zminu",
        &key,
        OPENER,
        "2101",
        &[],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert_eq!(shift_state(s.db()).await, "OPENED");
    assert_eq!(docs_of(s.db(), "SHIFT_OPEN").await, 1);

    // ── a sale with two lines, one with УКТЗЕД and two excise stamps ──
    let key = form_field(&r.body, &konsol("prodazh"), "idem");
    let r = submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", SALE).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let docs = sell_docs(&s).await;
    assert_eq!(docs.len(), 1);
    let (payload, _, total, _, cashier, state) = &docs[0];
    assert_eq!(state, "ACK");
    assert_eq!(*total, Some(SALE_TOTAL), "the ledger's total");
    assert_eq!(cashier.as_deref(), Some(OPENER));
    assert!(payload.contains("\"uktzed\":\"2208208400\""), "{payload}");
    assert!(
        payload.contains("\"excise_stamps\":[\"ABCD000001\",\"ABCD000002\"]"),
        "{payload}"
    );
    let shown = visible_text(&r.body);
    assert!(
        shown.contains("450,98\u{a0}грн"),
        "the page shows the ledger's total: {shown}"
    );
    let sfn: String = sqlx::query_scalar(
        "SELECT server_fiscal_no FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'SELL'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert!(shown.contains(&sfn), "the fiscal number is shown");
    let sent_after_sale = s.dps.sent();

    // ── the same form again (a double click / the browser resubmitting) ──
    let again = submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", SALE).await;
    assert_eq!(again.status.as_u16(), 200, "{}", visible_text(&again.body));
    assert_eq!(
        sell_docs(&s).await.len(),
        1,
        "a resubmitted form issues nothing new"
    );
    assert!(
        visible_text(&again.body).contains("вже було надіслано"),
        "the page says the form was already sent"
    );
    assert_eq!(
        s.dps.sent(),
        sent_after_sale,
        "nothing new went to the tax service"
    );

    // ── the same sale from 1C, through the ingress core ──
    let resp = handle_command(
        &sale_from_1c("1c-sale-1"),
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    assert!(
        matches!(resp.body, IngressBody::Success(_)),
        "1C's sale: {resp:?}"
    );
    let docs = sell_docs(&s).await;
    assert_eq!(docs.len(), 2);
    assert_eq!(
        docs[0], docs[1],
        "the console's sale is, in the ledger, exactly 1C's (payload, hash, total, cashier)"
    );
    let inbox = sell_inbox(&s).await;
    assert_eq!(inbox.len(), 2);
    assert_eq!(
        inbox[0], inbox[1],
        "and so is its inbox row (protocol, operation, driver, payload, hash, cashier)"
    );
    assert_eq!(inbox[0].0, "REST");
    assert_eq!(inbox[0].2.as_deref(), Some(DRIVER));

    // ── X report: the shift so far, nothing written ──
    let docs_before_x: i64 = count(
        s.db(),
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
    )
    .await;
    let key = form_field(&again.body, &konsol("x-zvit"), "idem");
    let r = submit(&s, &cookie, &csrf, "x-zvit", &key, OPENER, "2101", &[]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let shown = visible_text(&r.body);
    assert!(shown.contains("X-звіт"), "{shown}");
    assert!(shown.contains("902,00\u{a0}грн"), "two sales: {shown}");
    assert_eq!(
        count(
            s.db(),
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?"
        )
        .await,
        docs_before_x,
        "an X report writes no document"
    );

    // ── a return by the sale's fiscal number: one bread back ──
    let page = console_page(&s, &cookie, &format!("?chek={sfn}")).await;
    let ret_action = konsol("povernennia");
    let key = form_field(&page.body, &ret_action, "idem");
    assert_eq!(form_field(&page.body, &ret_action, "chek"), sfn);
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "povernennia",
        &key,
        OPENER,
        "2101",
        &[
            ("chek", &sfn),
            ("rqty_0", "1"),
            ("rqty_1", "0"),
            ("pay", "1"),
        ],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let (ret_total, ret_payload): (Option<i64>, String) = sqlx::query_as(
        "SELECT total_sum_kop, payload_json FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'RETURN' AND state = 'ACK'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(ret_total, Some(2550));
    assert!(
        ret_payload.contains(&format!("\"return_check_number\":\"{sfn}\"")),
        "the return names the sale: {ret_payload}"
    );
    assert!(
        !ret_payload.contains("Горілка"),
        "only the bread is returned"
    );

    // ── Z by a plain cashier: refused by the write path's own rule ──
    let key = form_field(&r.body, &konsol("z-zvit"), "idem");
    let refused = submit(&s, &cookie, &csrf, "z-zvit", &key, PLAIN, "2101", &[]).await;
    assert_eq!(
        refused.status.as_u16(),
        422,
        "{}",
        visible_text(&refused.body)
    );
    assert!(
        visible_text(&refused.body).contains("SHIFT_CLOSE_BY_OTHER_CASHIER"),
        "{}",
        visible_text(&refused.body)
    );
    assert_eq!(shift_state(s.db()).await, "OPENED");
    assert_eq!(docs_of(s.db(), "Z_REPORT").await, 0);

    // ── Z by the senior cashier: the shift closes ──
    let key = form_field(&refused.body, &konsol("z-zvit"), "idem");
    let r = submit(&s, &cookie, &csrf, "z-zvit", &key, SENIOR, "2101", &[]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert_eq!(docs_of(s.db(), "Z_REPORT").await, 1);
    assert_eq!(shift_state(s.db()).await, "CLOSED");
    prro::db::invariant_scan::assert_clean(s.db()).await;

    // Every console command is audited, the admin page as its actor.
    let audited = count(
        s.db(),
        "SELECT COUNT(*) FROM audit_log WHERE entity_id = ? \
         AND event_type = 'ADMIN_UI_CONSOLE_COMMAND' AND actor = 'admin_ui'",
    )
    .await;
    assert_eq!(
        audited, 7,
        "open, sale, sale again, X, return, refused Z, Z"
    );
}

/// A wrong cashier PIN: refused, nothing in the inbox or the ledger; the form keeps its key
/// (nothing was recorded under it), and with the right PIN the same form goes through.
#[tokio::test]
async fn a_wrong_cashier_pin_issues_nothing() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vidkryty-zminu",
        &key,
        OPENER,
        "0000",
        &[],
    )
    .await;
    assert_eq!(r.status.as_u16(), 400, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains("Невірний PIN касира"));
    let inbox = count(
        s.db(),
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ?",
    )
    .await;
    let docs = count(
        s.db(),
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
    )
    .await;
    assert_eq!((inbox, docs), (0, 0), "a wrong PIN writes nothing");
    assert_eq!(s.dps.sent(), 0);
    assert_eq!(shift_state(s.db()).await, "CLOSED");
    let failed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'ADMIN_UI_LOGIN_FAILED' \
         AND entity_id = ? AND event_payload_json LIKE '%\"role\":\"cashier\"%'",
    )
    .bind(OPENER)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(failed, 1, "the wrong entry is audited for that cashier");

    assert_eq!(
        form_field(&r.body, &konsol("vidkryty-zminu"), "idem"),
        key,
        "the form keeps its key"
    );
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vidkryty-zminu",
        &key,
        OPENER,
        "2101",
        &[],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert_eq!(shift_state(s.db()).await, "OPENED");
}

/// No session, a bad CSRF token, a foreign Origin: refused before anything is read or written.
#[tokio::test]
async fn no_session_bad_csrf_or_foreign_origin_issues_nothing() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");
    let form = [
        ("csrf", csrf.as_str()),
        ("idem", key.as_str()),
        ("cashier", OPENER),
        ("cashier_pin", "2101"),
    ];
    let path = konsol("vidkryty-zminu");

    let no_session = send(&s.router, post(&path, None, &form)).await;
    assert_eq!(no_session.status.as_u16(), 303, "to the sign-in page");
    assert_eq!(no_session.location(), Some("/login"));

    let mut bad = form;
    bad[0] = ("csrf", "0000");
    let bad_csrf = send(&s.router, post(&path, Some(&cookie), &bad)).await;
    assert_eq!(bad_csrf.status.as_u16(), 403);

    let foreign = send(
        &s.router,
        post_with(&path, Some(&cookie), &form, Some("http://evil.example")),
    )
    .await;
    assert_eq!(foreign.status.as_u16(), 403);
    let no_origin = send(&s.router, post_with(&path, Some(&cookie), &form, None)).await;
    assert_eq!(no_origin.status.as_u16(), 403);

    let inbox = count(
        s.db(),
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ?",
    )
    .await;
    assert_eq!(inbox, 0);
    assert_eq!(shift_state(s.db()).await, "CLOSED");
    assert_eq!(s.dps.sent(), 0);
}

/// A cashier changes their own PIN: the factory one stops working for them, the new one works,
/// and the factory-PIN warning no longer names them.
#[tokio::test]
async fn a_cashier_changes_their_pin() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let r = send(
        &s.router,
        post(
            &konsol("pin-kasyra"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("cashier", OPENER),
                ("current", "2101"),
                ("new", "4321"),
                ("confirm", "4321"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let shown = visible_text(&r.body);
    assert!(shown.contains("PIN касира змінено"), "{shown}");
    let warning = shown
        .split("ще діє")
        .nth(1)
        .and_then(|t| t.split("Змініть").next())
        .unwrap_or_default()
        .to_string();
    assert!(!warning.contains(OPENER), "{warning}");
    assert!(warning.contains(PLAIN), "{warning}");

    let key = form_field(&r.body, &konsol("vidkryty-zminu"), "idem");
    let old = submit(
        &s,
        &cookie,
        &csrf,
        "vidkryty-zminu",
        &key,
        OPENER,
        "2101",
        &[],
    )
    .await;
    assert_eq!(old.status.as_u16(), 400, "the factory PIN no longer works");
    let new = submit(
        &s,
        &cookie,
        &csrf,
        "vidkryty-zminu",
        &key,
        OPENER,
        "4321",
        &[],
    )
    .await;
    assert_eq!(new.status.as_u16(), 200, "{}", visible_text(&new.body));
    assert_eq!(shift_state(s.db()).await, "OPENED");
}

/// An offline register: the same write path takes the console's sale offline
/// (`OFFLINE_LOCAL_ACK`, nothing sent), and the page shows the sale's offline code.
#[tokio::test]
async fn an_offline_register_issues_from_the_console_with_its_offline_code() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");
    let r = submit(
        &s,
        &cookie,
        &csrf,
        "vidkryty-zminu",
        &key,
        OPENER,
        "2101",
        &[],
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    prro::admin::go_offline(s.db(), FN, "console test: network down")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..10).map(|j| format!("OFFCODE{j:03}")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("codes");
    let sent_online = s.dps.sent();

    let page = console_page(&s, &cookie, "").await;
    assert!(
        visible_text(&page.body).contains("офлайн"),
        "the mode is shown"
    );
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    let r = submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", SALE).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let docs = sell_docs(&s).await;
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].5, "OFFLINE_LOCAL_ACK");
    assert_eq!(docs[0].2, Some(SALE_TOTAL));
    assert_eq!(s.dps.sent(), sent_online, "nothing sent while offline");
    let code: String = sqlx::query_scalar(
        "SELECT oc.dps_code FROM offline_codes oc JOIN fiscal_documents fd \
         ON oc.consumed_by_document_id = fd.document_id \
         WHERE fd.fiscal_number = ? AND fd.doc_type = 'SELL'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    let shown = visible_text(&r.body);
    assert!(shown.contains("Офлайн-код"), "{shown}");
    assert!(
        shown.contains(&code),
        "the sale's own offline code {code}: {shown}"
    );
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// A stand with a shift opened from the console, and the page's session: `(stand, cookie, csrf)`.
async fn with_an_open_shift() -> (Stand, String, String) {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console_page(&s, &cookie, "").await;
    let key = form_field(&page.body, &konsol("vidkryty-zminu"), "idem");
    let op = "vidkryty-zminu";
    let r = submit(&s, &cookie, &csrf, op, &key, OPENER, "2101", &[]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    (s, cookie, csrf)
}

/// The register's one sale: `(state, the number printed on it)`; it is an issued document.
async fn the_issued_sale(s: &Stand) -> (String, String) {
    let (state, offline_no, server_no, code): (
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT state, offline_fiscal_no, server_fiscal_no, offline_dps_code \
         FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert!(
        prro::db::repositories::fiscal_documents::is_issued(
            &state,
            offline_no,
            server_no.as_deref()
        ),
        "fixture: {state}"
    );
    let printed = code.or(server_no).expect("the number on the paper");
    (state, printed)
}

/// Is the sale `number` found by the console's "return by receipt number": its first line offered?
async fn found_for_a_return(s: &Stand, cookie: &str, number: &str) -> bool {
    let page = console_page(s, cookie, &format!("?chek={number}")).await;
    let offered = page.body.contains("name=\"rqty_0\"");
    let refused = visible_text(&page.body).contains("у цій касі не знайдено");
    assert_ne!(offered, refused, "{}", visible_text(&page.body));
    offered
}

/// A receipt the customer holds is returned by its number whatever its delivery is doing: a sale
/// issued online that waits for its confirmation, and one issued offline that the drain sent before
/// the link was lost again (the register sells offline meanwhile).
#[tokio::test]
async fn an_issued_sale_not_confirmed_yet_is_found_for_a_return_by_its_number() {
    // Online: the send answered with a number, the confirmation not reached.
    let (s, cookie, csrf) = with_an_open_shift().await;
    s.dps.last_chk_down_after(Some(0));
    let page = console_page(&s, &cookie, "").await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", SALE).await;
    let (state, number) = the_issued_sale(&s).await;
    assert_eq!(state, "SENT", "fixture");
    let online = found_for_a_return(&s, &cookie, &number).await;

    // Offline: the drain's confirmation of the session's BEGIN answered, of the sale not.
    let (s, cookie, csrf) = with_an_open_shift().await;
    prro::admin::go_offline(s.db(), FN, "console test: network down")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..10).map(|j| format!("OFFCODE{j:03}")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("codes");
    let page = console_page(&s, &cookie, "").await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", SALE).await;
    let (state, number) = the_issued_sale(&s).await;
    assert_eq!(state, "OFFLINE_LOCAL_ACK", "fixture");
    assert!(
        found_for_a_return(&s, &cookie, &number).await,
        "before the drain the same sale is found by the same number"
    );
    prro::admin::go_online(s.db(), FN, "console test: network back")
        .await
        .expect("GO_ONLINE");
    s.dps.last_chk_down_after(Some(1));
    prro::runtime::supervisor::drain_tick_for_testing(&s.app, &s.registry, &[FN.to_string()]).await;
    let (state, number) = the_issued_sale(&s).await;
    assert_eq!(state, "SENT", "fixture");
    assert!(number.starts_with("OFFCODE"), "fixture: {number}");
    let mode: String = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(s.db())
        .await
        .unwrap();
    assert_eq!(mode, "OFFLINE", "fixture: the drain interrupted");
    let offline = found_for_a_return(&s, &cookie, &number).await;

    assert_eq!(
        (online, offline),
        (true, true),
        "(online awaiting confirmation, offline in the drain) found by number"
    );
}

/// The return by number and the goods sold recently see the same sales, whatever the state (a
/// fixture walks the one sale through all of them): issued by `is_issued`, not ruled out by a
/// person, not never owed. One in manual reconciliation nobody ruled on is issued: found.
#[tokio::test]
async fn a_return_and_the_recent_goods_see_every_issued_sale_and_no_dead_one() {
    use prro::db::models::enums::DocState;
    use prro::db::repositories::{fiscal_documents as fd, register_views};

    let (s, cookie, csrf) = with_an_open_shift().await;
    let page = console_page(&s, &cookie, "").await;
    let key = form_field(&page.body, &konsol("prodazh"), "idem");
    submit(&s, &cookie, &csrf, "prodazh", &key, OPENER, "2101", SALE).await;
    let mut seen = Vec::new();
    for state in DocState::ALL.iter().copied() {
        // (offline origin, the tax service's number, ruled "not accepted")
        for (offline_no, number, ruled) in [
            (None, None, false),
            (None, Some("70000777"), false),
            (None, Some("70000777"), true),
            (Some(1_i64), None, false),
            (Some(1), None, true),
            (Some(1), Some("70000777"), false),
        ] {
            let written = sqlx::query(
                "UPDATE fiscal_documents SET state = ?1, offline_fiscal_no = ?2, \
                 offline_dps_code = CASE WHEN ?2 IS NULL THEN NULL ELSE 'OFFCODE777' END, \
                 server_fiscal_no = ?3, chain_superseded_at = CASE WHEN ?4 THEN '2026-12-26' END \
                 WHERE fiscal_number = ?5 AND doc_type = 'SELL'",
            )
            .bind(state.as_str())
            .bind(offline_no)
            .bind(number)
            .bind(ruled)
            .bind(FN)
            .execute(s.db())
            .await
            .unwrap();
            assert_eq!(written.rows_affected(), 1, "fixture");
            let never_owed = matches!(state, DocState::Cancelled | DocState::Aborted)
                || (state == DocState::Rejected && number.is_none());
            let expected = fd::is_issued(state.as_str(), offline_no, number)
                && !fd::is_ruled_out(state.as_str(), ruled)
                && !never_owed;

            let printed = offline_no.map_or("70000777", |_| "OFFCODE777");
            let by_number = register_views::issued_sale_by_number(s.db(), FN, printed)
                .await
                .unwrap()
                .is_some();
            let recent = register_views::recent_sale_payloads(s.db(), FN, 10)
                .await
                .unwrap()
                .len();
            assert_eq!(
                (by_number, recent),
                (expected, usize::from(expected)),
                "{state:?}, offline {offline_no:?}, number {number:?}, ruled out {ruled}"
            );
            seen.push(expected);
        }
    }
    assert!(seen.contains(&true) && seen.contains(&false), "{seen:?}");
}

/// An admin page without the service's write path (not run by the service) says so.
#[tokio::test]
async fn without_the_service_write_path_the_console_is_unavailable() {
    let s = stand_with(false).await;
    let (cookie, _) = sign_in(&s.router).await;
    let r = send(&s.router, get(&format!("/kasa/{FN}/konsol"), Some(&cookie))).await;
    assert_eq!(r.status.as_u16(), 503);
    assert!(visible_text(&r.body).contains("Каса-консоль недоступна"));
}

/// The cashier PIN change is folded away — except while a cashier of the register still has
/// the factory PIN: then the warning says "change it at the bottom" and the part is drawn open.
/// Once every cashier has a PIN of their own, it is folded again.
#[tokio::test]
async fn the_pin_change_is_open_while_a_cashier_has_the_factory_pin() {
    const OPEN: &str = "<details class=\"card\" open><summary><h2>PIN касира</h2></summary>";
    const FOLDED: &str = "<details class=\"card\"><summary><h2>PIN касира</h2></summary>";
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(&s.router, get(&format!("/kasa/{FN}/konsol"), Some(&cookie))).await;
    assert!(
        visible_text(&page.body).contains("заводський PIN касира (2101) ще діє"),
        "{}",
        visible_text(&page.body)
    );
    assert!(page.body.contains(OPEN), "{}", page.body);
    assert!(!page.body.contains(FOLDED), "{}", page.body);

    let mut last = page;
    for (cashier, pin) in [(OPENER, "4321"), (PLAIN, "5432"), (SENIOR, "6543")] {
        last = send(
            &s.router,
            post(
                &konsol("pin-kasyra"),
                Some(&cookie),
                &[
                    ("csrf", &csrf),
                    ("cashier", cashier),
                    ("current", "2101"),
                    ("new", pin),
                    ("confirm", pin),
                ],
            ),
        )
        .await;
        assert_eq!(last.status.as_u16(), 200, "{}", visible_text(&last.body));
    }
    assert!(
        !visible_text(&last.body).contains("ще діє"),
        "{}",
        visible_text(&last.body)
    );
    assert!(last.body.contains(FOLDED), "{}", last.body);
    assert!(!last.body.contains(OPEN), "{}", last.body);
}
