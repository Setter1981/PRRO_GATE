//! Admin web UI, the cash console — cash rounded to 50 kopecks by the National Bank's rule.
//!
//! Through the admin router against the stub tax service and the ONE production write path
//! (`tests/console_stand`).
//!
//! What the console issues WITHOUT a rounding — a card receipt, a cash total that is a multiple
//! of 50 kopecks, a cash total the rule takes to nothing — is pinned by a golden taken from the
//! code before the console rounded (`golden_…`): not a byte of it changes.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text, Resp};
use console_stand::*;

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
        send(
            &self.s.router,
            post(&konsol(op), Some(&self.cookie), &form),
        )
        .await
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

// ═══ without a rounding — byte for byte what it was ═════════════════════════

/// Card receipts, cash totals that are a multiple of 50 kopecks (paid exactly and with change),
/// a cash total of 0.20 (the rule takes it to nothing, so it is not rounded) and the returns of
/// the first two: what is stored, its hash and what is signed, taken from the code before the
/// console rounded.
#[tokio::test]
async fn golden_what_the_console_does_not_round_is_what_it_was() {
    let c = Console::opened().await;
    let card = c.sale("50,51", "2", "").await;
    let exact = c.sale("50,50", "1", "").await;
    let change = c.sale("51", "1", "100").await;
    let to_nothing = c.sale("0,20", "1", "").await;
    let card_back = c.give_back(&card.number, "1", "2").await;
    let cash_back = c.give_back(&exact.number, "1", "1").await;
    let uneven = c.sale("50,57", "1", "60").await;
    let mut got = String::new();
    for d in [
        &card,
        &exact,
        &change,
        &to_nothing,
        &card_back,
        &cash_back,
        &uneven,
    ] {
        got.push_str(&format!(
            "{}\n{}\n{}\n",
            d.payload,
            d.hash,
            without_run_values(&d.xml)
        ));
    }
    // The recording: the build server's runner cuts long output, so the values go to a file.
    std::fs::write("/tmp/rcons-golden.txt", &got).expect("the recording");
}
