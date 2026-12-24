//! Admin web UI, the cash console — cash rounded by the register's setting: to 10 kopecks (no
//! setting made: that), to 50, or not at all.
//!
//! Through the admin router against the stub tax service and the ONE production write path
//! (`tests/console_stand`).
//!
//! What the console issues WITHOUT a rounding — a card receipt, a cash total that is a multiple
//! of 50 kopecks, a cash total the rule takes to nothing, any receipt of a register that does not
//! round — is pinned by a golden taken from the code before the console rounded (`golden_…`): not
//! a byte of it changes.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text, Resp};
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};

// ── the console ─────────────────────────────────────────────────────────────

/// A stand with its shift opened from the console, signed in.
struct Console {
    s: Stand,
    cookie: String,
    csrf: String,
}

impl Console {
    async fn opened() -> Self {
        let s = stand().await;
        let (cookie, csrf) = sign_in(&s.router).await;
        let c = Self { s, cookie, csrf };
        c.issued("vidkryty-zminu", "", &[]).await;
        c
    }

    /// [`Self::opened`] on a register that rounds by `mode`.
    async fn rounding(mode: &str) -> Self {
        let c = Self::opened().await;
        c.set_rounding(mode).await;
        c
    }

    /// The setting changed on the register's settings page.
    async fn set_rounding(&self, mode: &str) {
        let r = send(
            &self.s.router,
            post(
                &format!("/kasa/{FN}/nalashtuvannia/zaokruhlennia"),
                Some(&self.cookie),
                &[("csrf", &self.csrf), ("mode", mode)],
            ),
        )
        .await;
        assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    }

    /// The console page, with the query `query`.
    async fn page(&self, query: &str) -> Resp {
        let path = format!("/kasa/{FN}/konsol{query}");
        let r = send(&self.s.router, get(&path, Some(&self.cookie))).await;
        assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
        r
    }

    /// The form `op` sent with the key `key`.
    async fn submit(&self, op: &str, key: &str, fields: &[(&str, &str)]) -> Resp {
        let mut form: Vec<(&str, &str)> = vec![
            ("csrf", &self.csrf),
            ("idem", key),
            ("cashier", OPENER),
            ("cashier_pin", "2101"),
        ];
        form.extend_from_slice(fields);
        send(&self.s.router, post(&konsol(op), Some(&self.cookie), &form)).await
    }

    /// The form `op` of the page `query` with a fresh key, which must be issued.
    async fn issued(&self, op: &str, query: &str, fields: &[(&str, &str)]) -> Resp {
        let key = form_field(&self.page(query).await.body, &konsol(op), "idem");
        let r = self.submit(op, &key, fields).await;
        assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
        r
    }

    /// A sale of one good priced `price`, paid by the form `pay`, `received` typed.
    async fn sale(&self, price: &str, pay: &str, received: &str) -> Seen {
        self.issued("prodazh", "", &sale_form(price, pay, received))
            .await;
        self.last().await
    }

    /// A return of `qty` of the one line of the receipt `number`, by the form `pay`.
    async fn give_back(&self, number: &str, qty: &str, pay: &str) -> Seen {
        self.issued(
            "povernennia",
            &format!("?chek={number}"),
            &[("chek", number), ("rqty_0", qty), ("pay", pay)],
        )
        .await;
        self.last().await
    }

    /// The register's latest document.
    async fn last(&self) -> Seen {
        let (payload, hash, number, xml): (String, String, String, Vec<u8>) = sqlx::query_as(
            "SELECT fd.payload_json, lower(hex(fd.payload_sha256_canonical)), \
             fd.server_fiscal_no, f.content FROM fiscal_documents fd \
             JOIN document_files f ON f.document_id = fd.document_id AND f.kind = 'PAYLOAD_XML' \
             WHERE fd.fiscal_number = ? ORDER BY fd.lnd DESC LIMIT 1",
        )
        .bind(FN)
        .fetch_one(self.s.db())
        .await
        .expect("a document");
        Seen {
            payload,
            hash,
            number,
            xml: prro::xml::cp1251::decode(&xml).expect("cp1251 text"),
        }
    }
}

/// One issued document as the ledger holds it.
struct Seen {
    payload: String,
    hash: String,
    number: String,
    xml: String,
}

impl Seen {
    /// What is stored, its hash and what is signed — without what differs from run to run — are
    /// the recorded ones.
    fn assert_is(&self, (payload, hash, xml): (&str, &str, &str), mode: &str) {
        assert_eq!(self.payload, payload, "{mode}");
        assert_eq!(self.hash, hash, "{mode}");
        assert_eq!(without_run_values(&self.xml), xml, "{mode}");
    }
}

/// The sale form for one good priced `price` (quantity 1).
fn sale_form<'a>(price: &'a str, pay: &'a str, received: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name_0", "Хліб"),
        ("code_0", "101"),
        ("price_0", price),
        ("qty_0", "1"),
        ("group_0", "1"),
        ("pay", pay),
        ("received", received),
    ]
}

/// `xml` without what differs from run to run: every date (`YYYYMMDD`) and time
/// (`YYYYMMDDHHMMSS`) becomes `@`, and so does the content of `<MAC>`.
fn without_run_values(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut digits = String::new();
    for c in xml.chars().chain(std::iter::once('\0')) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if matches!(digits.len(), 8 | 14) && digits.starts_with("20") {
            out.push('@');
        } else {
            out.push_str(&digits);
        }
        digits.clear();
        if c != '\0' {
            out.push(c);
        }
    }
    if let (Some(open), Some(close)) = (out.find("<MAC"), out.find("</MAC>")) {
        let from = open + out[open..].find('>').expect("the MAC tag's end") + 1;
        out.replace_range(from..close, "@");
    }
    out
}

/// The one `<M …></M>` line of a receipt.
fn cash_line(xml: &str) -> &str {
    let at = xml.find("<M ").expect("a payment line");
    assert_eq!(xml.matches("<M ").count(), 1, "{xml}");
    &xml[at..at + xml[at..].find("</M>").expect("</M>") + "</M>".len()]
}

/// The money entries of the result on a console page, `(id, sum)` as shown.
fn result(body: &str) -> Vec<(String, String)> {
    let at = body.find("id=\"result\"").expect("a result");
    let block = &body[at..at + body[at..].find("</section>").unwrap()];
    block
        .split("<dd class=\"num\" id=\"")
        .skip(1)
        .map(|entry| {
            let (id, rest) = entry.split_once("\">").unwrap();
            (
                id.to_string(),
                rest[..rest.find("</dd>").unwrap()].to_string(),
            )
        })
        .collect()
}

/// `(id, sum)` pairs as [`result`] gives them; the sums without their currency.
fn entries(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(id, sum)| (id.to_string(), format!("{sum}\u{a0}грн")))
        .collect()
}

/// A sale by the point-of-sale program through the ingress core: two goods, 30.00 and 20.57, in
/// cash, rounded by 0.03 up — to 10 kopecks, not by the table, which takes 50.57 down to 50.50. Its
/// fiscal number.
async fn sale_off_the_table(c: &Console, key: &str) -> String {
    let cmd: CanonicalCommand = serde_json::from_value(serde_json::json!({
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
                {"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 3000,
                 "tax_group_1": 1, "tax_group_2": 0, "article_code": 101},
                {"name": "Молоко", "quantity_milli": 1000, "price_kopecks": 2057,
                 "tax_group_1": 1, "tax_group_2": 0, "article_code": 102}
            ],
            "payments": [{"type": "CASH", "amount_kopecks": 5060}],
            "totals": {"sale_kopecks": 5057, "return_kopecks": 0},
            "cash_rounding_kopecks": 3
        }
    }))
    .expect("the wire command");
    let resp = handle_command(
        &cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        c.s.app.db(),
        c.s.app.db_secure(),
        c.s.write_path.as_ref(),
    )
    .await;
    assert!(matches!(resp.body, IngressBody::Success(_)), "{resp:?}");
    c.last().await.number
}

// ═══ a sale ══════════════════════════════════════════════════════════════════

/// To 50 kopecks, 238.37 with 240.00 handed over: rounded up by 0.13, 238.50 to pay, 1.50 back — on
/// the result, on a replay of the same form, and in the signed receipt.
#[tokio::test]
async fn a_cash_sale_is_rounded_and_the_change_counts_from_the_sum_to_pay() {
    let c = Console::rounding("fifty").await;
    let key = form_field(&c.page("").await.body, &konsol("prodazh"), "idem");
    let form = sale_form("238,37", "1", "240");
    let r = c.submit("prodazh", &key, &form).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let shown = entries(&[
        ("total", "238,37"),
        ("rounding", "0,13"),
        ("to-pay", "238,50"),
        ("change", "1,50"),
    ]);
    assert_eq!(result(&r.body), shown);
    let words = visible_text(&r.body);
    assert!(words.contains("Заокруглення"), "{words}");
    assert!(words.contains("До сплати"), "{words}");
    let sale = c.last().await;
    assert_eq!(
        cash_line(&sale.xml),
        r#"<M N="2" NM="Готівка" RM="150" SM="24000" SMB="23837" SMP="13" T="0"></M>"#
    );
    assert!(sale.xml.contains(r#" SM="23837" TS=""#), "{}", sale.xml);

    let again = c.submit("prodazh", &key, &form).await;
    assert_eq!(result(&again.body), shown, "the same form answers the same");
    assert_eq!(docs_of(c.s.db(), "SELL").await, 1);
    prro::db::invariant_scan::assert_clean(c.s.db()).await;
}

/// 50.51 (50.50 by either rule; no setting made here): nothing typed — 50.50 is paid; 50.40 typed —
/// refused by the page naming 50.50, nothing recorded; 50.50 typed under the same key — issued
/// without change.
#[tokio::test]
async fn cash_received_is_judged_against_the_rounded_sum() {
    let c = Console::opened().await;
    let down = r#"<M N="2" NM="Готівка" SM="5050" SMB="5051" SMM="1" T="0"></M>"#;
    let shown = entries(&[
        ("total", "50,51"),
        ("rounding", "\u{2212}0,01"),
        ("to-pay", "50,50"),
    ]);
    let r = c.issued("prodazh", "", &sale_form("50,51", "1", "")).await;
    assert_eq!(result(&r.body), shown);
    assert_eq!(cash_line(&c.last().await.xml), down);

    let key = form_field(&r.body, &konsol("prodazh"), "idem");
    let short = c
        .submit("prodazh", &key, &sale_form("50,51", "1", "50,40"))
        .await;
    assert_eq!(short.status.as_u16(), 400);
    let words = visible_text(&short.body);
    assert!(
        words.contains(
            "Отримано готівкою менше, ніж до сплати після заокруглення (50,50\u{a0}грн)."
        ),
        "{words}"
    );
    assert_eq!(docs_of(c.s.db(), "SELL").await, 1, "nothing issued");
    assert_eq!(form_field(&short.body, &konsol("prodazh"), "idem"), key);

    let r = c
        .submit("prodazh", &key, &sale_form("50,51", "1", "50,50"))
        .await;
    assert_eq!(result(&r.body), shown);
    assert_eq!(cash_line(&c.last().await.xml), down);
}

/// Each choice on a sale of 50.35 and on a cash return of one line (20.57) of a rounded sale: to 10
/// kopecks where nothing was ever set, by the table, not at all, and to 10 kopecks again — the
/// setting changed with the shift open is the next receipt's.
#[tokio::test]
async fn the_registers_setting_rounds_the_next_receipt() {
    let c = Console::opened().await;
    c.sale("500", "1", "").await;
    let sold = sale_off_the_table(&c, "1c-rounded").await;
    let rows = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM cash_rounding_settings")
            .fetch_one(c.s.db())
            .await
            .unwrap()
    };
    assert_eq!(rows().await, 0, "no register has a row of its own");
    for (mode, sale_line, part_line) in [
        (
            None,
            r#"SM="5040" SMB="5035" SMP="5" T="0""#,
            r#"SM="2060" SMB="2057" SMP="3" T="0""#,
        ),
        (
            Some("fifty"),
            r#"SM="5050" SMB="5035" SMP="15" T="0""#,
            r#"SM="2050" SMB="2057" SMM="7" T="0""#,
        ),
        (
            Some("none"),
            r#"NM="Готівка" SM="5035" T="0""#,
            r#"NM="Готівка" SM="2057" T="0""#,
        ),
        (
            Some("ten"),
            r#"SM="5040" SMB="5035" SMP="5" T="0""#,
            r#"SM="2060" SMB="2057" SMP="3" T="0""#,
        ),
    ] {
        if let Some(mode) = mode {
            c.set_rounding(mode).await;
        }
        let sale = c.sale("50,35", "1", "").await;
        assert!(cash_line(&sale.xml).contains(sale_line), "{}", sale.xml);
        c.issued(
            "povernennia",
            &format!("?chek={sold}"),
            &[
                ("chek", &sold),
                ("rqty_0", "0"),
                ("rqty_1", "1"),
                ("pay", "1"),
            ],
        )
        .await;
        let part = c.last().await;
        assert!(cash_line(&part.xml).contains(part_line), "{}", part.xml);
    }
    assert_eq!(rows().await, 1);
    prro::db::invariant_scan::assert_clean(c.s.db()).await;
}

/// To 10 kopecks: the change counts from the rounded sum; an ending of 1-4 goes down.
#[tokio::test]
async fn to_ten_kopecks_the_change_counts_from_the_sum_to_pay() {
    let c = Console::opened().await;
    let r = c
        .issued("prodazh", "", &sale_form("238,37", "1", "240"))
        .await;
    assert_eq!(
        result(&r.body),
        entries(&[
            ("total", "238,37"),
            ("rounding", "0,03"),
            ("to-pay", "238,40"),
            ("change", "1,60"),
        ])
    );
    let r = c.issued("prodazh", "", &sale_form("10,34", "1", "")).await;
    assert_eq!(
        result(&r.body),
        entries(&[
            ("total", "10,34"),
            ("rounding", "\u{2212}0,04"),
            ("to-pay", "10,30"),
        ])
    );
}

/// A card sale, a cash total that is a multiple of 50 kopecks and one its rule would take to
/// nothing are not rounded, nor does the result speak of a rounding; a register that does not round
/// rounds no cash total.
#[tokio::test]
async fn what_is_not_rounded_shows_no_rounding() {
    let c = Console::opened().await;
    let card = r#"<M N="2" NM="Картка" SM="5057" T="1"></M>"#;
    let half = r#"<M N="2" NM="Готівка" SM="5050" T="0"></M>"#;
    let twenty = r#"<M N="2" NM="Готівка" SM="20" T="0"></M>"#;
    let four = r#"<M N="2" NM="Готівка" SM="4" T="0"></M>"#;
    let uneven = r#"<M N="2" NM="Готівка" SM="5057" T="0"></M>"#;
    for (mode, price, pay, line) in [
        ("fifty", "50,57", "2", card),
        ("fifty", "50,50", "1", half),
        ("fifty", "0,20", "1", twenty),
        ("ten", "50,57", "2", card),
        ("ten", "50,50", "1", half),
        ("ten", "0,04", "1", four),
        ("none", "50,57", "1", uneven),
    ] {
        c.set_rounding(mode).await;
        let r = c.issued("prodazh", "", &sale_form(price, pay, "")).await;
        assert_eq!(result(&r.body), entries(&[("total", price)]));
        let sale = c.last().await;
        assert_eq!(cash_line(&sale.xml), line);
        // Nor is its return.
        let back = c.give_back(&sale.number, "1", pay).await;
        assert_eq!(cash_line(&back.xml), line);
    }
}

// ═══ a return ════════════════════════════════════════════════════════════════

/// A sale of 50.57 rounded by its program 0.03 up, on a register whose console rounds by the
/// table. The whole of it given back in cash: 50.60, as it was paid. A part of it — a line, or every
/// line with less of one — is rounded by the table. To a card nothing is rounded.
#[tokio::test]
async fn a_whole_return_gives_back_what_was_paid_and_a_part_goes_by_the_table() {
    let c = Console::rounding("fifty").await;
    // The drawer holds more than any of the returns takes.
    c.sale("500", "1", "").await;
    let number = sale_off_the_table(&c, "1c-off-table").await;
    for (qty, pay, line, shown) in [
        (
            ["1", "1"],
            "1",
            r#"SM="5060" SMB="5057" SMP="3" T="0""#,
            entries(&[
                ("total", "50,57"),
                ("rounding", "0,03"),
                ("to-pay", "50,60"),
            ]),
        ),
        (
            ["0", "1"],
            "1",
            r#"SM="2050" SMB="2057" SMM="7" T="0""#,
            entries(&[
                ("total", "20,57"),
                ("rounding", "\u{2212}0,07"),
                ("to-pay", "20,50"),
            ]),
        ),
        (
            ["0,5", "1"],
            "1",
            r#"SM="3550" SMB="3557" SMM="7" T="0""#,
            entries(&[
                ("total", "35,57"),
                ("rounding", "\u{2212}0,07"),
                ("to-pay", "35,50"),
            ]),
        ),
        (
            ["1", "1"],
            "2",
            r#"SM="5057" T="1""#,
            entries(&[("total", "50,57")]),
        ),
    ] {
        let fields = [
            ("chek", number.as_str()),
            ("rqty_0", qty[0]),
            ("rqty_1", qty[1]),
            ("pay", pay),
        ];
        let r = c
            .issued("povernennia", &format!("?chek={number}"), &fields)
            .await;
        assert_eq!(result(&r.body), shown, "{qty:?} {pay}");
        let words = visible_text(&r.body);
        assert_eq!(words.contains("Повернуто покупцю"), pay == "1", "{words}");
        let back = c.last().await;
        assert!(back.xml.contains(r#"<C T="1">"#), "{}", back.xml);
        assert!(cash_line(&back.xml).contains(line), "{}", back.xml);
    }
    prro::db::invariant_scan::assert_clean(c.s.db()).await;
}

/// The whole of a sale the console itself rounded comes back as it was paid, whatever the setting is
/// by then; a sale paid by card and given back in cash was not rounded, so its return goes by the
/// setting.
#[tokio::test]
async fn a_whole_return_of_a_console_sale() {
    let c = Console::rounding("fifty").await;
    c.sale("500", "1", "").await;
    let sale = c.sale("238,37", "1", "240").await;
    let by_card = c.sale("238,37", "2", "").await;
    let as_paid = r#"SM="23850" SMB="23837" SMP="13" T="0""#;
    for (mode, of_the_card_sale) in [
        ("fifty", as_paid),
        ("ten", r#"SM="23840" SMB="23837" SMP="3" T="0""#),
        ("none", r#"NM="Готівка" SM="23837" T="0""#),
    ] {
        c.set_rounding(mode).await;
        c.sale("500", "1", "").await;
        let back = c.give_back(&sale.number, "1", "1").await;
        assert!(cash_line(&back.xml).contains(as_paid), "{}", back.xml);
        let back = c.give_back(&by_card.number, "1", "1").await;
        assert!(
            cash_line(&back.xml).contains(of_the_card_sale),
            "{}",
            back.xml
        );
    }
}

// ═══ the forms ═══════════════════════════════════════════════════════════════

/// The sale and the return form say how the register rounds cash, once each; a register with no
/// cash form says nothing of it.
#[tokio::test]
async fn the_forms_say_how_cash_is_rounded() {
    let c = Console::opened().await;
    let sale = c.sale("50,51", "1", "").await;
    let form = |body: &str, op: &str| {
        let at = body
            .find(&format!("action=\"{}\"", konsol(op)))
            .expect("the form");
        body[at..at + body[at..].find("</form>").unwrap()].to_string()
    };
    let query = format!("?chek={}", sale.number);
    for (mode, hint) in [
        (
            None,
            "Готівка заокруглюється до 10 копійок (налаштування каси).",
        ),
        (
            Some("fifty"),
            "Готівка заокруглюється до 50 копійок (налаштування каси).",
        ),
        (
            Some("none"),
            "Готівка не заокруглюється (налаштування каси).",
        ),
        (
            Some("ten"),
            "Готівка заокруглюється до 10 копійок (налаштування каси).",
        ),
    ] {
        if let Some(mode) = mode {
            c.set_rounding(mode).await;
        }
        let page = c.page(&query).await.body;
        assert_eq!(page.matches("(налаштування каси)").count(), 2, "{mode:?}");
        assert!(form(&page, "prodazh").contains(hint), "{mode:?}");
        assert!(form(&page, "povernennia").contains(hint), "{mode:?}");
    }

    sqlx::query("UPDATE payment_methods SET is_active = 0 WHERE fn = ? AND pay_index = 1")
        .bind(FN)
        .execute(c.s.app.db_secure())
        .await
        .unwrap();
    assert!(!c.page(&query).await.body.contains("(налаштування каси)"));
}

// ═══ without a rounding — byte for byte what it was ═════════════════════════

/// Card receipts, cash totals that are a multiple of 50 kopecks (paid exactly and with change),
/// a cash total of 0.20 (the rule takes it to nothing, so it is not rounded) and the returns of
/// the first two, whatever the register's setting; a cash sale of 50.57 on a register that does not
/// round: what is stored, its hash and what is signed, taken from the code before the console
/// rounded.
#[tokio::test]
async fn golden_what_the_console_does_not_round_is_what_it_was() {
    let golden = [
        (
            r#"{"items":[{"code":"101","name":"Хліб","price_kop":5051,"quantity_thousandths":1000,"sum_kop":5051,"tax_group_1":1}],"payments":[{"name":"Картка","sum_kop":5051,"type_code":"1"}]}"#,
            "1785c88b0f09eae5da8cbc60eaf403ebfc8ac70f3872a24464557d676a2c50d8",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="2" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="0"><P C="101" N="1" NM="Хліб" PRC="5051" Q="1000" SM="5051" TX="1"></P><M N="2" NM="Картка" SM="5051" T="1"></M><E FN="4000000055" N="3" NO="2" SM="5051" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="842" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
        ),
        (
            r#"{"items":[{"code":"101","name":"Хліб","price_kop":5050,"quantity_thousandths":1000,"sum_kop":5050,"tax_group_1":1}],"payments":[{"name":"Готівка","sum_kop":5050,"type_code":"0"}]}"#,
            "6f1e91d5d3bf924568ecf657af34ffe5fc6ef0c91b515c5b51077d681f36432b",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="3" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="0"><P C="101" N="1" NM="Хліб" PRC="5050" Q="1000" SM="5050" TX="1"></P><M N="2" NM="Готівка" SM="5050" T="0"></M><E FN="4000000055" N="3" NO="3" SM="5050" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="842" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
        ),
        (
            r#"{"items":[{"code":"101","name":"Хліб","price_kop":5100,"quantity_thousandths":1000,"sum_kop":5100,"tax_group_1":1}],"payments":[{"name":"Готівка","rm":4900,"sum_kop":10000,"type_code":"0"}]}"#,
            "ef021a4858306bbc55c29da2650cbe1f0333e6041c0691438f8eeab80ba70e41",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="4" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="0"><P C="101" N="1" NM="Хліб" PRC="5100" Q="1000" SM="5100" TX="1"></P><M N="2" NM="Готівка" RM="4900" SM="10000" T="0"></M><E FN="4000000055" N="3" NO="4" SM="5100" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="850" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
        ),
        (
            r#"{"items":[{"code":"101","name":"Хліб","price_kop":20,"quantity_thousandths":1000,"sum_kop":20,"tax_group_1":1}],"payments":[{"name":"Готівка","sum_kop":20,"type_code":"0"}]}"#,
            "7fef36613d7e5ccdb8fe31ef7edf60616565f54cdb1d859b5c75037c2404e0dd",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="5" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="0"><P C="101" N="1" NM="Хліб" PRC="20" Q="1000" SM="20" TX="1"></P><M N="2" NM="Готівка" SM="20" T="0"></M><E FN="4000000055" N="3" NO="5" SM="20" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="3" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
        ),
        (
            r#"{"items":[{"code":"101","name":"Хліб","price_kop":5051,"quantity_thousandths":1000,"sum_kop":5051,"tax_group_1":1}],"payments":[{"name":"Картка","sum_kop":5051,"type_code":"1"}],"return_check_number":"7000000001"}"#,
            "394c99cb18d32def554eb71a7753f870885a6e504bc6faff35be4cff1aacdedd",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="6" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="1"><P C="101" N="1" NM="Хліб" PRC="5051" Q="1000" SM="5051" TX="1"></P><M N="2" NM="Картка" SM="5051" T="1"></M><E FN="4000000055" N="3" NO="6" SM="5051" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="842" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
        ),
        (
            r#"{"items":[{"code":"101","name":"Хліб","price_kop":5050,"quantity_thousandths":1000,"sum_kop":5050,"tax_group_1":1}],"payments":[{"name":"Готівка","sum_kop":5050,"type_code":"0"}],"return_check_number":"7000000002"}"#,
            "70f728b2307a754c42908988b2486b24d7492c9eddc194058fccaa1e60321f60",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="7" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="1"><P C="101" N="1" NM="Хліб" PRC="5050" Q="1000" SM="5050" TX="1"></P><M N="2" NM="Готівка" SM="5050" T="0"></M><E FN="4000000055" N="3" NO="7" SM="5050" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="842" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
        ),
    ];
    let uneven_golden = (
        r#"{"items":[{"code":"101","name":"Хліб","price_kop":5057,"quantity_thousandths":1000,"sum_kop":5057,"tax_group_1":1}],"payments":[{"name":"Готівка","rm":943,"sum_kop":6000,"type_code":"0"}]}"#,
        "857433d9aa9debe6d5be20a8f1947fad9c61a05b9118ee2051cd7a7810c96e87",
        r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="8" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="0"><P C="101" N="1" NM="Хліб" PRC="5057" Q="1000" SM="5057" TX="1"></P><M N="2" NM="Готівка" RM="943" SM="6000" T="0"></M><E FN="4000000055" N="3" NO="8" SM="5057" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="843" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
    );
    for mode in ["ten", "fifty", "none"] {
        let c = Console::rounding(mode).await;
        let card = c.sale("50,51", "2", "").await;
        let exact = c.sale("50,50", "1", "").await;
        let change = c.sale("51", "1", "100").await;
        let to_nothing = c.sale("0,20", "1", "").await;
        let card_back = c.give_back(&card.number, "1", "2").await;
        let cash_back = c.give_back(&exact.number, "1", "1").await;
        let issued = [card, exact, change, to_nothing, card_back, cash_back];
        for (seen, golden) in issued.iter().zip(golden) {
            seen.assert_is(golden, mode);
        }
        if mode == "none" {
            let uneven = c.sale("50,57", "1", "60").await;
            uneven.assert_is(uneven_golden, mode);
        }
    }
}
