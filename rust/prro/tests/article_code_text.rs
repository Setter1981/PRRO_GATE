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

/// White space of a name copied from an accounting program is no reason to refuse a sale: a tab and
/// a line break (CR LF is one) are ONE space in the signed XML, in the stored payload and on the
/// paper. The same request again is that receipt.
#[tokio::test]
async fn a_tab_or_a_line_break_in_a_name_is_a_space_in_the_receipt() {
    let (s, r) = opened().await;
    // A payment form named before its setter judged it.
    sqlx::query("INSERT INTO payment_methods (fn, pay_index, name, iscash) VALUES (?, 5, ?, 0)")
        .bind(FN)
        .bind("Картка\tбанку")
        .execute(s.app.db_secure())
        .await
        .unwrap();
    let assert_spaces = |payload: &str, xml: &str, texts: &[&str]| {
        for text in texts {
            assert!(payload.contains(&format!(r#":"{text}""#)), "{payload}");
            assert!(xml.contains(&format!(r#"="{text}""#)), "{xml}");
        }
        for (broken, name) in [('\t', r"\t"), ('\r', r"\r"), ('\n', r"\n")] {
            assert!(!payload.contains(name), "{payload}");
            // (A line break between the document's own elements is not the text's.)
            assert!(!xml.contains(&format!("Кава{broken}")), "{xml}");
        }
    };
    for (idem, break_) in [("tab", "\t"), ("lf", "\n"), ("cr", "\r"), ("crlf", "\r\n")] {
        let mut cmd = full(idem, false);
        cmd["payload"]["goods"][0]["name"] = json!(format!("Кава{break_}зернова"));
        let slip = &mut cmd["payload"]["payments"][0]["acquirer_slip"];
        slip["operation_type"] = json!(format!("Оплата{break_}карткою"));
        slip["payment_system"] = json!(format!("Visa{break_}Gold"));
        let (status, answer) = post(&r, &cmd).await;
        assert_eq!(status, StatusCode::OK, "{idem}: {answer}");
        let (payload, _) = recorded(&s, idem).await;
        let xml = signed_xml(&s, &answer).await;
        let texts = ["Кава зернова", "Оплата карткою", "Visa Gold"];
        assert_spaces(&payload, &xml, &texts);
        assert!(prints(&answer, "Кава зернова"), "{answer}");
        assert_eq!(post(&r, &cmd).await, (StatusCode::OK, answer), "a replay");
    }

    let mut by_form = sale("form", json!(1));
    by_form["payload"]["payments"] =
        json!([{"type": "FORM", "form_index": 5, "amount_kopecks": 5000}]);
    let (status, answer) = post(&r, &by_form).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let xml = signed_xml(&s, &answer).await;
    assert_spaces(&recorded(&s, "form").await.0, &xml, &["Картка банку"]);

    // The cash advance builds its document apart from a sale's.
    let (status, answer) = post(&r, &sale("cash", json!(1))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let mut slip = full("", false)["payload"]["payments"][0]["acquirer_slip"].take();
    slip["operation_type"] = json!("Видача\tготівки");
    let advance = command(
        "CASH_ADVANCE_EPZ",
        "advance",
        json!({
            "direction": "SALE",
            "goods": [],
            "payments": [{"type": "CASHLESS_1", "amount_kopecks": 1000, "acquirer_slip": slip}],
            "totals": {"sale_kopecks": 0, "return_kopecks": 0},
        }),
    );
    let (status, answer) = post(&r, &advance).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let xml = signed_xml(&s, &answer).await;
    assert_spaces(&recorded(&s, "advance").await.0, &xml, &["Видача готівки"]);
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

/// ONE answer to "what does this text go into a document as": every text of a request that does, in
/// every place, is taken or refused by its kind (`cp1251::document_text`) — the refusal names the
/// field and nothing is minted —, and so are the payment form's name and the register's header in
/// their setters.
#[tokio::test]
async fn every_text_of_a_document_is_judged_by_one_rule() {
    /// Does a person read it, or is it an identifier.
    const FREE: bool = true;
    // (the text, what it is in a text for a person, whether an identifier may be it)
    const TEXTS: [(&str, Option<&str>, bool); 8] = [
        ("Кава-№1", Some("Кава-№1"), true),
        ("ґ«є»", Some("ґ«є»"), true),
        ("Р\tА", Some("Р А"), false),
        ("С\nА", Some("С А"), false),
        ("Т\r\nА", Some("Т А"), false),
        ("К🍺", None, false),
        ("К→", None, false),
        ("К\u{7}", None, false),
    ];
    const NOT_WRITABLE: &str = "DOCUMENT_TEXT_INVALID";
    let slip = |name, kind| {
        let at = format!("/payload/payments/0/acquirer_slip/{name}");
        (at, name, kind)
    };
    let good = |name, kind| (format!("/payload/goods/0/{name}"), name, kind);
    let fields = [
        good("name", FREE),
        good("barcode", !FREE),
        good("uktzed", !FREE),
        slip("merchant_id", !FREE),
        slip("terminal_id", !FREE),
        slip("operation_type", FREE),
        slip("pan", !FREE),
        slip("approval_code", !FREE),
        slip("payment_system", FREE),
        slip("transaction_code", !FREE),
    ];
    let (s, r) = opened().await;
    let mut wrong = Vec::new();
    for (t, (text, free, identifier)) in TEXTS.into_iter().enumerate() {
        let mut judge = |field: &str, kind: bool, code: &str, named: &str, told: Outcome| {
            let right = if (kind == FREE && free.is_some()) || (kind != FREE && identifier) {
                told.status == 200
            } else {
                told.is_a_clean_refusal(named) && told.code == code
            };
            if !right {
                wrong.push(format!("{field} {text:?}: {told:?}"));
            }
        };
        for (at, name, kind) in &fields {
            let mut cmd = full(&format!("{name}-{t}"), false);
            *cmd.pointer_mut(at).unwrap() = json!(text);
            let told = ring(&s, &r, &cmd).await;
            judge(name, *kind, NOT_WRITABLE, name, told);
        }
        let mut coded = full(&format!("code-{t}"), false);
        coded["payload"]["goods"][0]["article_code"] = json!(text);
        let (told, field) = (ring(&s, &r, &coded).await, "article_code");
        judge(field, !FREE, "ARTICLE_CODE_INVALID", "код товару", told);
        let mut back = full(&format!("back-{t}"), true);
        back["return_check_number"] = json!(text);
        let (told, field) = (ring(&s, &r, &back).await, "return_check_number");
        judge(field, !FREE, "RETURN_CHECK_NUMBER_INVALID", field, told);

        // A payment form's name in its setters; and, stored before they judged it, in a sale.
        let (main, secure) = (s.db(), s.app.db_secure());
        let form = 10 + i64::try_from(t).unwrap();
        let rs2 = HashSet::new();
        let name_of = |form: i64| {
            sqlx::query_scalar::<_, String>(
                "SELECT name FROM payment_methods WHERE fn = ? AND pay_index = ?",
            )
            .bind(FN)
            .bind(form)
            .fetch_optional(secure)
        };
        let set = cli::add_payment_method(main, secure, &rs2, FN, form, text, false).await;
        assert_eq!(set.is_ok(), free.is_some(), "the setter, {text:?}: {set:?}");
        assert_eq!(name_of(form).await.unwrap().as_deref(), free, "{text:?}");
        if free.is_none() {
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
        judge("the form's name", FREE, NOT_WRITABLE, "форма оплати", told);

        let header = HeaderValues {
            org_name: Some(text),
            point_name: Some(text),
            address: Some(text),
            tax_number: "12345678",
            vat_number: None,
        };
        let kept = header.check_texts().ok();
        for kept in [
            kept.as_ref().map(|h| h.org_name.as_str()),
            kept.as_ref().map(|h| h.point_name.as_str()),
            kept.as_ref().map(|h| h.address.as_str()),
        ] {
            assert_eq!(kept, free, "{text:?}");
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The other setter of a payment form's name writes it the same way.
#[tokio::test]
async fn a_payment_form_is_renamed_by_the_same_rule() {
    let s = stand_with(false).await;
    let (main, secure, rs2) = (s.db(), s.app.db_secure(), HashSet::new());
    cli::add_payment_method(main, secure, &rs2, FN, 5, "Бонус", false)
        .await
        .expect("added");
    let rename = |name| cli::update_payment_method(main, secure, &rs2, FN, 5, Some(name), None);
    rename("Картка\r\nбанку").await.expect("renamed");
    let refused = rename("Картка\u{7}").await;
    assert!(
        matches!(refused, Err(CfgAdminError::PaymentNameNotWritable(_))),
        "{refused:?}"
    );
    let name: String =
        sqlx::query_scalar("SELECT name FROM payment_methods WHERE fn = ? AND pay_index = 5")
            .bind(FN)
            .fetch_one(secure)
            .await
            .unwrap();
    assert_eq!(name, "Картка банку");
}

/// CONSTRUCTED: the request recorded under `idem` is the one an older gateway took, `text` in it as
/// it was given (`given` — as JSON writes it).
async fn recorded_as_given(s: &Stand, idem: &str, text: &str, given: &str) {
    let (payload, _) = recorded(s, idem).await;
    let taken = payload.replace(&format!(r#""{text}""#), &format!(r#""{given}""#));
    assert_ne!(taken, payload);
    sqlx::query(
        "UPDATE ingress_inbox SET payload_json = ?, payload_sha256_canonical = ? \
         WHERE idempotency_key = ?",
    )
    .bind(&taken)
    .bind(Sha256::digest(taken.as_bytes()).to_vec())
    .bind(idem)
    .execute(s.db())
    .await
    .unwrap();
}

/// A receipt issued with a text the ingress did not judge yet — a control character, a tab in the
/// good's or in the payment form's name: its repeat is still answered that receipt, not the new
/// refusal and not a conflict. Another good under its key is a conflict as ever.
#[tokio::test]
async fn a_receipt_already_issued_is_repeated_as_it_was() {
    let (s, r) = opened().await;
    for (idem, text, given, sent) in [
        ("x", "Кава", r"Кава\u0007", "Кава\u{7}"),
        ("tab", "Кава зернова", r"Кава\tзернова", "Кава\tзернова"),
    ] {
        let (status, first) = post(&r, &sale_of(idem, text)).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        recorded_as_given(&s, idem, text, given).await;
        let again = post(&r, &sale_of(idem, sent)).await;
        assert_eq!(again.0, StatusCode::OK, "{idem}: {}", again.1);
        assert_eq!(again.1["document_id"], first["document_id"], "{idem}");
    }
    let (status, other) = post(&r, &sale_of("tab", "Кава\tмелена")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{other}");

    sqlx::query("UPDATE payment_methods SET name = ? WHERE fn = ? AND pay_index = 1")
        .bind("Готівка\tгрн")
        .bind(FN)
        .execute(s.app.db_secure())
        .await
        .unwrap();
    let cmd = sale("form", json!(1));
    let (status, first) = post(&r, &cmd).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    recorded_as_given(&s, "form", "Готівка грн", r"Готівка\tгрн").await;
    let again = post(&r, &cmd).await;
    assert_eq!(again.0, StatusCode::OK, "{}", again.1);
    assert_eq!(again.1["document_id"], first["document_id"]);
}
