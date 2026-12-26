//! `article_code` of an ingress line: a number, as it always was, or text (an accounting system
//! whose codes are not numbers). Through the real ingress router over the console stand: the one
//! production write path, real migrated databases, a stub tax service that accepts everything
//! (nothing contacts a real server). All values are synthetic.

mod admin_ui_common;
mod common;
mod console_stand;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::admin_w4_z0::{self as cli, CfgAdminError};
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::register_header::HeaderValues;
use prro::xml::cp1251::text_fault;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use tower::ServiceExt;

/// A fresh register with its shift open, and its listener's router.
async fn opened() -> (Stand, Router) {
    let s = stand_with(false).await;
    let r = router(IngressState {
        main_pool: s.app.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: s.write_path.clone(),
        key_valid_to: None,
        registry: None,
    });
    let totals = json!({"sale_kopecks": 0, "return_kopecks": 0});
    let open = command(
        "SHIFT_OPEN",
        "open",
        json!({"direction": "SALE", "totals": totals}),
    );
    let (status, v) = post(&r, &open).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    (s, r)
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

/// A cash sale of one good for 50.00 whose code is `code`, as the request states it.
fn sale(idem: &str, code: Value) -> Value {
    command(
        "SELL",
        idem,
        json!({
            "direction": "SALE",
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": 5000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": code}],
            "payments": [{"type": "CASH", "amount_kopecks": 5000}],
            "totals": {"sale_kopecks": 5000, "return_kopecks": 0},
        }),
    )
}

/// `POST /v1/ingress/webcheck?print=1` with `cmd`.
async fn post(r: &Router, cmd: &Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/ingress/webcheck?print=1&width=40")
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

/// The payload and its hash (hex) the inbox recorded under `idem`.
async fn recorded(s: &Stand, idem: &str) -> (String, String) {
    sqlx::query_as(
        "SELECT payload_json, lower(hex(payload_sha256_canonical)) FROM ingress_inbox \
         WHERE idempotency_key = ?",
    )
    .bind(idem)
    .fetch_one(s.db())
    .await
    .expect("the inbox row")
}

/// The signed XML of the document an answer names.
async fn signed_xml(s: &Stand, answer: &Value) -> String {
    let bytes: Vec<u8> = sqlx::query_scalar(
        "SELECT content FROM document_files WHERE lower(hex(document_id)) = ? \
         AND kind = 'PAYLOAD_XML'",
    )
    .bind(answer["document_id"].as_str().unwrap())
    .fetch_one(s.db())
    .await
    .expect("the document's XML");
    prro::xml::cp1251::decode(&bytes).expect("cp1251 text")
}

fn prints(answer: &Value, code: &str) -> bool {
    answer["print"]["lines"]
        .as_array()
        .unwrap_or_else(|| panic!("a print block: {answer}"))
        .iter()
        .any(|l| l.as_str().unwrap().contains(code))
}

/// A number is stored as it always was, and the text of that number is the same request: the same
/// payload and hash, so each replays the other.
#[tokio::test]
async fn a_number_is_what_it_was_and_its_text_is_the_same_request() {
    let (s, r) = opened().await;
    let (status, first) = post(&r, &sale("a", json!(101))).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (payload, _) = recorded(&s, "a").await;
    assert!(payload.contains(r#""code":"101""#), "{payload}");
    let xml = signed_xml(&s, &first).await;
    assert!(xml.contains(r#" C="101""#), "{xml}");
    assert!(prints(&first, "101"), "{first}");

    assert_eq!(post(&r, &sale("a", json!("101"))).await.1, first);

    let (status, second) = post(&r, &sale("b", json!("101"))).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(recorded(&s, "b").await, recorded(&s, "a").await);
}

/// Text reaches the signed line, the stored receipt and the paper exactly as given — leading
/// zeros and Cyrillic included; another text under the same key is another request.
#[tokio::test]
async fn a_text_code_is_signed_and_printed_as_given() {
    let (s, r) = opened().await;
    let longest = "Я".repeat(64);
    for (idem, code) in [("a", "А-12/ї"), ("b", "007"), ("c", longest.as_str())] {
        let cmd = sale(idem, json!(code));
        let (status, answer) = post(&r, &cmd).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let (payload, _) = recorded(&s, idem).await;
        assert!(
            payload.contains(&format!(r#""code":"{code}""#)),
            "{payload}"
        );
        let xml = signed_xml(&s, &answer).await;
        assert!(xml.contains(&format!(r#" C="{code}""#)), "{xml}");
        // The longest is wrapped on the paper.
        let printed: String = code.chars().take(20).collect();
        assert!(prints(&answer, &printed), "{answer}");
        assert_eq!(post(&r, &cmd).await.1, answer, "a replay");
    }
    let (status, v) = post(&r, &sale("b", json!(7))).await;
    assert_eq!(status, StatusCode::CONFLICT, "007 is not 7: {v}");
}

/// What cannot be a code is refused before the inbox, with the reason and the good's name.
#[tokio::test]
async fn a_text_that_cannot_be_a_code_is_refused() {
    let (s, r) = opened().await;
    let counts = || async {
        let mut n = Vec::new();
        for table in ["ingress_inbox", "fiscal_documents"] {
            let rows: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(s.db())
                .await
                .unwrap();
            n.push(rows);
        }
        n
    };
    let before = counts().await;
    for (code, reason) in [
        (String::new(), "порожній"),
        ("  ".to_string(), "порожній"),
        ("1".repeat(65), "65 знаків, найбільше — 64"),
        ("А\n1".to_string(), "керівний символ U+000A"),
        ("А→1".to_string(), "немає в windows-1251"),
    ] {
        let (status, v) = post(&r, &sale("x", json!(code))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{code:?}: {v}");
        assert_eq!(v["error_code"], "ARTICLE_CODE_INVALID", "{v}");
        let text = v["error_message"].as_str().unwrap();
        assert!(text.contains(reason) && text.contains("Товар"), "{text}");
    }
    assert_eq!(counts().await, before, "nothing recorded");
    // Neither a number nor text: the request itself is unreadable.
    for code in [json!(1.5), json!(-1), json!(true), json!(["1"])] {
        let (status, v) = post(&r, &sale("x", code.clone())).await;
        assert!(status.is_client_error(), "{code}: {v}");
    }
    assert_eq!(counts().await, before, "nothing recorded");
}

// ── the other texts of a receipt ────────────────────────────────────────────

/// What a sale came to.
#[derive(Debug)]
struct Outcome {
    status: u16,
    /// The error's code, or `-`.
    #[allow(dead_code)] // told in the failure's text
    code: String,
    message: String,
    /// `(state, lnd)` of every document the sale minted.
    minted: Vec<(String, i64)>,
    /// Local numbers it consumed.
    numbers: i64,
    /// The signed XML carries a raw control character.
    #[allow(dead_code)] // told in the failure's text
    control_character_signed: bool,
    #[allow(dead_code)] // told in the failure's text
    node_mode: String,
}

impl Outcome {
    /// Refused in plain words, naming `text`'s owner, before anything was minted.
    fn is_a_clean_refusal(&self, named: &str) -> bool {
        (400..500).contains(&self.status)
            && self.message.contains(named)
            && self.minted.is_empty()
            && self.numbers == 0
    }
}

async fn ring(s: &Stand, r: &Router, cmd: &Value) -> Outcome {
    let next = "SELECT next_lnd FROM node_state WHERE fiscal_number = ?";
    let first = count(s.db(), next).await;
    let (status, v) = post(r, cmd).await;
    let minted: Vec<(String, i64, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT d.state, d.lnd, f.content FROM fiscal_documents d \
         LEFT JOIN document_files f ON f.document_id = d.document_id AND f.kind = 'PAYLOAD_XML' \
         WHERE d.fiscal_number = ? AND d.lnd >= ? ORDER BY d.lnd",
    )
    .bind(FN)
    .bind(first)
    .fetch_all(s.db())
    .await
    .unwrap();
    let node_mode = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(s.db())
        .await
        .unwrap();
    Outcome {
        status: status.as_u16(),
        code: v["error_code"].as_str().unwrap_or("-").to_string(),
        message: v["error_message"].as_str().unwrap_or_default().to_string(),
        control_character_signed: minted
            .iter()
            .any(|(.., xml)| xml.as_ref().is_some_and(|x| x.contains(&0x07))),
        minted: minted.into_iter().map(|(st, lnd, _)| (st, lnd)).collect(),
        numbers: count(s.db(), next).await - first,
        node_mode,
    }
}

/// The sale of [`sale`] with its good named `name`.
fn sale_of(idem: &str, name: &str) -> Value {
    let mut cmd = sale(idem, json!(1));
    cmd["payload"]["goods"][0]["name"] = json!(name);
    cmd
}

/// Operator decision 2026-12-16: a character outside windows-1251 is refused with a plain text —
/// at the ingress, before a document is minted, like in the product code.
#[tokio::test]
async fn a_name_with_a_character_outside_windows_1251_is_refused_before_anything_is_minted() {
    let (s, r) = opened().await;
    let told = ring(&s, &r, &sale_of("x", "Кава 🍺")).await;
    assert!(told.is_a_clean_refusal("Кава"), "{told:?}");
}

/// A control character breaks the document's XML: refused the same way.
#[tokio::test]
async fn a_name_with_a_control_character_is_refused_before_anything_is_minted() {
    let (s, r) = opened().await;
    let told = ring(&s, &r, &sale_of("x", "Кава\u{7}")).await;
    assert!(told.is_a_clean_refusal("Кава"), "{told:?}");
}

/// A payment form's name goes into every receipt paid with it: the setter refuses a name no
/// receipt can carry — or, failing that, the receipt is refused before anything is minted.
#[tokio::test]
async fn a_payment_form_no_receipt_can_name_is_refused_by_the_setter() {
    let (s, r) = opened().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let mut told = Vec::new();
    for (index, name) in [(5, "Картка 💳"), (6, "Картка\u{7}")] {
        let number = index.to_string();
        let form: [(&str, &str); 3] = [("csrf", &csrf), ("pay_index", &number), ("name", name)];
        let path = format!("/kasa/{FN}/nalashtuvannia/oplaty");
        let page = admin_ui_common::post(&path, Some(&cookie), &form);
        let setter = admin_ui_common::send(&s.router, page).await.status.as_u16();
        let mut cmd = sale(&format!("p{index}"), json!(1));
        cmd["payload"]["payments"] =
            json!([{"type": "FORM", "form_index": index, "amount_kopecks": 5000}]);
        let paid = ring(&s, &r, &cmd).await;
        let correct = setter == 400 || paid.is_a_clean_refusal("Картка");
        if !correct {
            told.push(format!("{name:?}: the setter {setter}, the sale {paid:?}"));
        }
    }
    assert!(told.is_empty(), "{told:#?}");
}

/// A card sale of 50.00 with a whole bank slip, a barcode and a УКТ ЗЕД code; `back` — the return
/// of it, which names a receipt.
fn full(idem: &str, back: bool) -> Value {
    let mut cmd = sale(idem, json!("А-1"));
    let slip = json!({
        "payment_form_index": 2, "merchant_id": "ACQ", "terminal_id": "T1",
        "operation_type": "Оплата", "pan": "**** 1234", "approval_code": "A1",
        "payment_system": "Visa", "transaction_code": "R1", "fee_kopecks": 0,
        "cashier_signature_placeholder": false, "cardholder_signature_placeholder": false,
    });
    let payload = &mut cmd["payload"];
    payload["goods"][0]["barcode"] = json!("4820000000001");
    payload["goods"][0]["uktzed"] = json!("1905");
    payload["payments"] =
        json!([{"type": "CASHLESS_1", "amount_kopecks": 5000, "acquirer_slip": slip}]);
    if back {
        payload["direction"] = json!("RETURN");
        payload["totals"] = json!({"sale_kopecks": 0, "return_kopecks": 5000});
        cmd["command_type"] = json!("RETURN");
        cmd["return_check_number"] = json!("123");
    }
    cmd
}

/// ONE answer to "may this text go into a document": every text of a request that does, in every
/// place, is taken or refused as `text_fault` says — the refusal names the field and nothing is
/// minted —, and so are the payment form's name and the register's header in their setters.
#[tokio::test]
async fn every_text_of_a_document_is_judged_by_one_rule() {
    const TEXTS: [&str; 6] = ["Кава-№1", "ґ«є»", "К🍺", "К→", "К\u{7}", "К\nА"];
    const NOT_WRITABLE: &str = "DOCUMENT_TEXT_INVALID";
    let slip = |name| (format!("/payload/payments/0/acquirer_slip/{name}"), name);
    let good = |name| (format!("/payload/goods/0/{name}"), name);
    let mut fields = vec![good("name"), good("barcode"), good("uktzed")];
    fields.extend([
        slip("merchant_id"),
        slip("terminal_id"),
        slip("operation_type"),
        slip("pan"),
        slip("approval_code"),
        slip("payment_system"),
        slip("transaction_code"),
    ]);
    let (s, r) = opened().await;
    let mut wrong = Vec::new();
    for (t, text) in TEXTS.into_iter().enumerate() {
        let writable = text_fault(text).is_none();
        assert_eq!(writable, t < 2, "{text:?}");
        let mut judge = |field: &str, code: &str, named: &str, told: Outcome| {
            let right = if writable {
                told.status == 200
            } else {
                told.is_a_clean_refusal(named) && told.code == code
            };
            if !right {
                wrong.push(format!("{field} {text:?}: {told:?}"));
            }
        };
        for (at, name) in &fields {
            let mut cmd = full(&format!("{name}-{t}"), false);
            *cmd.pointer_mut(at).unwrap() = json!(text);
            judge(name, NOT_WRITABLE, name, ring(&s, &r, &cmd).await);
        }
        let mut coded = full(&format!("code-{t}"), false);
        coded["payload"]["goods"][0]["article_code"] = json!(text);
        let told = ring(&s, &r, &coded).await;
        judge("article_code", "ARTICLE_CODE_INVALID", "код товару", told);
        let mut back = full(&format!("back-{t}"), true);
        back["return_check_number"] = json!(text);
        let told = ring(&s, &r, &back).await;
        let field = "return_check_number";
        judge(field, "RETURN_CHECK_NUMBER_INVALID", field, told);

        // A payment form's name in its setter; and, stored before the setter judged it, in a sale.
        let (main, secure) = (s.db(), s.app.db_secure());
        let form = 10 + i64::try_from(t).unwrap();
        let rs2 = HashSet::new();
        let set = cli::add_payment_method(main, secure, &rs2, FN, form, text, false).await;
        assert_eq!(set.is_ok(), writable, "the setter, {text:?}: {set:?}");
        if !writable {
            let refused = matches!(set, Err(CfgAdminError::PaymentNameNotWritable(_)));
            assert!(refused, "{text:?}: {set:?}");
            sqlx::query(
                "INSERT INTO payment_methods (fn, pay_index, name, iscash) VALUES (?, ?, ?, 0)",
            )
            .bind(FN)
            .bind(form)
            .bind(text)
            .execute(secure)
            .await
            .unwrap();
        }
        let mut by_form = sale(&format!("form-{t}"), json!(1));
        by_form["payload"]["payments"] =
            json!([{"type": "FORM", "form_index": form, "amount_kopecks": 5000}]);
        let told = ring(&s, &r, &by_form).await;
        judge("the form's name", NOT_WRITABLE, "форма оплати", told);

        let header = HeaderValues {
            org_name: Some(text),
            point_name: Some(text),
            address: Some(text),
            tax_number: "12345678",
            vat_number: None,
        };
        assert_eq!(header.check_texts().is_ok(), writable, "{text:?}");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A receipt issued with a text the ingress did not judge yet: its repeat is still answered that
/// receipt, not the new refusal.
#[tokio::test]
async fn a_receipt_already_issued_is_repeated_as_it_was() {
    let (s, r) = opened().await;
    let (status, first) = post(&r, &sale_of("x", "Кава")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    // Constructed: the recorded request is the one an older gateway took.
    let (payload, _) = recorded(&s, "x").await;
    let taken = payload.replace("Кава", "Кава\\u0007");
    assert_ne!(taken, payload);
    sqlx::query(
        "UPDATE ingress_inbox SET payload_json = ?, payload_sha256_canonical = ? \
         WHERE idempotency_key = 'x'",
    )
    .bind(&taken)
    .bind(Sha256::digest(taken.as_bytes()).to_vec())
    .execute(s.db())
    .await
    .unwrap();
    let again = post(&r, &sale_of("x", "Кава\u{7}")).await;
    assert_eq!(again.0, StatusCode::OK, "{}", again.1);
    assert_eq!(again.1["document_id"], first["document_id"]);
}
