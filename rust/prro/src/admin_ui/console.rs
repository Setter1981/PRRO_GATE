//! Каса-консоль (slice B): a cashier issues documents by hand when the point-of-sale program
//! hangs — open a shift, a sale, a return by receipt number, service cash in / out, an X and a
//! Z report.
//!
//! **The same path as a request from the point-of-sale program.** Every form builds the wire
//! [`CanonicalCommand`] the REST ingress deserialises from 1C and hands it to THE ingress core,
//! [`handle_command`], with the register's REST listener's `driver_id`, `Protocol::Rest` and the
//! service's ONE write path ([`AdminUiState::with_console`]). Classification, conversion, the
//! idempotent inbox, the register's write lease, the cashier rules (who may sell in a shift, who
//! may close it, who may move service cash), offline work and its codes — all of it is the write
//! path's, exactly as for 1C. This module writes nothing to the ledger itself.
//!
//! **One document per form.** Every drawn form carries its own idempotency key
//! (`console-<32 hex>`, minted when the form is drawn); the shift's form — one cashier and PIN
//! for opening, the X and the Z report — carries one key per button, as the value the pressed
//! button sends (`shift_form`). A double click or a resubmitted form
//! posts the same key, and the inbox answers with the document already issued (a replay)
//! instead of issuing a second one. A refusal before the inbox (a wrong PIN, a form error)
//! keeps the key; anything that reached the inbox gets a fresh form.
//!
//! **Who issues it.** Every POST names a cashier of the register and carries THAT cashier's PIN
//! (`ui_credentials`, role `cashier`, subject = the cashier's id — the id that signs the
//! document and that the shift and role rules judge; one PIN per person on every register;
//! factory default 2101 until changed here; 5 wrong → 5 minutes lock, as the admin PIN). A wrong
//! PIN writes nothing to the ledger. The admin session, its CSRF token and the Origin / Host
//! checks apply on top.
//!
//! **The numbers shown are the ledger's.** The result is read back from `fiscal_documents` —
//! local number, fiscal number or offline code, total — never the form's own arithmetic.
//!
//! **Printing** (receipt printing slice B1): the console itself prints nothing — its result
//! links to the print page (`admin_ui::print`) of the document it issued (or of the X report);
//! with the register's `console_auto_print` setting on, that link carries `auto=1` (the page
//! prints on load). The page is read-only: following the link changes nothing.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use sha2::{Digest, Sha256};

use super::glossary::{self, Tone};
use super::html::{self, esc, money, RegisterTab};
use super::ledger::{rounding_line, ZTotals};
use super::pages::{badge, format_qty, internal_error, now, session, signed_in_page, to_login};
use super::pin::{self, CheckOutcome, DEFAULT_PIN};
use super::security::Session;
use super::settings::{notice, post_guard};
use super::{AdminSettings, AdminUiState, AUDIT_ACTOR};
use crate::db::models::enums::{Protocol, Severity};
use crate::db::models::ids::DriverId;
use crate::db::repositories::cash_rounding_settings::{self, CashRoundingMode};
use crate::db::repositories::register_views::{self, DocumentView};
use crate::db::repositories::ui_credentials::UiRole;
use crate::db::repositories::{
    audit_log, cashier_roles, driver_tax_mapping, fiscal_number_config, node_state, operators,
    print_settings,
};
use crate::runtime::ingress::convert::{cash_rounding_of, table_rounding_kop, ten_rounding_kop};
use crate::runtime::ingress::dto::{
    ArticleCode, CanonicalCommand, CanonicalErrorResponse, CanonicalPayment, CanonicalResponse,
    CommandType, FiscalLine, PaymentKind, ReceiptDirection, ReceiptPayload, Totals, SCHEMA_VERSION,
};
use crate::runtime::ingress::handler::{handle_command, IngressBody};
use crate::runtime::ingress::seam::WritePathEntry;

type FormMap = Form<HashMap<String, String>>;

/// Lines on the sale form.
pub const SALE_LINES: usize = 6;
/// Prefix of the console's idempotency keys.
pub const IDEM_PREFIX: &str = "console-";
/// Audit event of one console command (its outcome included).
pub const AUDIT_EVENT: &str = "ADMIN_UI_CONSOLE_COMMAND";
/// How many latest sales the "recent goods" list is read from.
const RECENT_SALES: i64 = 30;
/// How many recent goods are suggested.
const RECENT_GOODS: usize = 15;

/// What a console form does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleOp {
    OpenShift,
    Sale,
    Return,
    ServiceIn,
    ServiceOut,
    XReport,
    ZReport,
}

impl ConsoleOp {
    pub const ALL: [ConsoleOp; 7] = [
        ConsoleOp::OpenShift,
        ConsoleOp::Sale,
        ConsoleOp::Return,
        ConsoleOp::ServiceIn,
        ConsoleOp::ServiceOut,
        ConsoleOp::XReport,
        ConsoleOp::ZReport,
    ];

    /// The last path segment of the form's POST.
    pub fn path(self) -> &'static str {
        match self {
            ConsoleOp::OpenShift => "vidkryty-zminu",
            ConsoleOp::Sale => "prodazh",
            ConsoleOp::Return => "povernennia",
            ConsoleOp::ServiceIn => "vnesennia",
            ConsoleOp::ServiceOut => "vydacha",
            ConsoleOp::XReport => "x-zvit",
            ConsoleOp::ZReport => "z-zvit",
        }
    }

    fn from_path(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.path() == s)
    }

    fn title(self) -> &'static str {
        match self {
            ConsoleOp::OpenShift => "Відкрити зміну",
            ConsoleOp::Sale => "Продаж",
            ConsoleOp::Return => "Повернення",
            ConsoleOp::ServiceIn => "Службове внесення",
            ConsoleOp::ServiceOut => "Службова видача",
            ConsoleOp::XReport => "X-звіт",
            ConsoleOp::ZReport => "Z-звіт (закрити зміну)",
        }
    }

    fn command_type(self) -> CommandType {
        match self {
            ConsoleOp::OpenShift => CommandType::ShiftOpen,
            ConsoleOp::Sale => CommandType::Sell,
            ConsoleOp::Return => CommandType::Return,
            ConsoleOp::ServiceIn => CommandType::ServiceIn,
            ConsoleOp::ServiceOut => CommandType::ServiceOut,
            ConsoleOp::XReport => CommandType::XReport,
            ConsoleOp::ZReport => CommandType::ZReport,
        }
    }
}

/// A fresh idempotency key for one drawn form.
pub fn new_idempotency_key() -> String {
    let t = super::security::random_token();
    format!("{IDEM_PREFIX}{}", &t[..32])
}

/// Is `key` a key this console minted (`console-` + 32 lowercase hex)? Anything else is refused,
/// so a form can never reuse — or collide with — a key of the point-of-sale program.
pub fn is_console_key(key: &str) -> bool {
    key.strip_prefix(IDEM_PREFIX).is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

// ───────────────────────────── parsing ─────────────────────────────

/// A non-negative decimal with up to `scale` fraction digits ("12,50", "0.357", "3") as an
/// integer in units of 10^-scale. No floating point anywhere: kopecks and thousandths stay
/// integers end to end.
pub fn parse_fixed(s: &str, scale: u32) -> Option<u64> {
    let t: String = s
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| if c == ',' { '.' } else { c })
        .collect();
    if t.is_empty() {
        return None;
    }
    let (int, frac) = match t.split_once('.') {
        Some((i, f)) => (i, f),
        None => (t.as_str(), ""),
    };
    if (int.is_empty() && frac.is_empty())
        || frac.len() > scale as usize
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let int_v: u64 = if int.is_empty() { 0 } else { int.parse().ok()? };
    let mut frac_s = frac.to_string();
    while frac_s.len() < scale as usize {
        frac_s.push('0');
    }
    let frac_v: u64 = if frac_s.is_empty() {
        0
    } else {
        frac_s.parse().ok()?
    };
    int_v.checked_mul(10u64.pow(scale))?.checked_add(frac_v)
}

/// A line's full price — the converter's own rule (`price × quantity / 1000`, half-up to the
/// kopeck), so the declared receipt total is what the write path charges.
fn line_sum_kop(price_kop: u64, qty_milli: u64) -> Option<u64> {
    price_kop
        .checked_mul(qty_milli)?
        .checked_add(500)
        .map(|v| v / 1000)
}

/// A product code for a line typed without one: the code the same name had in a recent sale,
/// else a stable number made from the name (`9xxxxxx` — recognisably the console's).
/// A recent sale's code goes on as it was sold, a text code (`"A-12"`) included.
fn code_for(name: &str, typed: Option<u64>, recent: &[RecentGood]) -> ArticleCode {
    if let Some(c) = typed {
        return c.into();
    }
    if let Some(g) = recent.iter().find(|g| g.name == name) {
        return ArticleCode::of_stored(&g.code);
    }
    let h = Sha256::digest(name.trim().to_lowercase().as_bytes());
    (9_000_000 + u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]])) % 1_000_000).into()
}

fn field<'a>(form: &'a HashMap<String, String>, name: &str) -> &'a str {
    form.get(name).map(|s| s.trim()).unwrap_or("")
}

/// Excise stamps as typed: separated by spaces, commas, semicolons or new lines. Each must be well
/// formed — the ingress's ONE rule (`convert::excise_stamp_is_well_formed`); nothing is corrected.
fn parse_stamps(s: &str) -> Result<Vec<String>, String> {
    let stamps: Vec<String> = s
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect();
    if !stamps
        .iter()
        .all(|x| crate::runtime::ingress::convert::excise_stamp_is_well_formed(x))
    {
        return Err(STAMP_SHAPE_TEXT.into());
    }
    Ok(stamps)
}

/// The cashier's words for a stamp that is not well formed.
const STAMP_SHAPE_TEXT: &str =
    "Акцизна марка — 4 латинські літери та 6 цифр, наприклад ABCD123456.";

/// One sale line as typed: `None` when the row is left empty.
fn parse_sale_line(
    form: &HashMap<String, String>,
    i: usize,
    tax_values: &[i64],
    recent: &[RecentGood],
) -> Result<Option<FiscalLine>, String> {
    let name = field(form, &format!("name_{i}"));
    let code = field(form, &format!("code_{i}"));
    let price = field(form, &format!("price_{i}"));
    let qty = field(form, &format!("qty_{i}"));
    let uktzed = field(form, &format!("uktzed_{i}"));
    let stamps = field(form, &format!("stamps_{i}"));
    // The item's barcode goes as typed (trimmed): the ingress takes any text for it (no rule
    // of its own), so neither does the form.
    let barcode = field(form, &format!("barcode_{i}"));
    if [name, code, price, uktzed, stamps, barcode]
        .iter()
        .all(|s| s.is_empty())
    {
        return Ok(None);
    }
    let n = i + 1;
    if name.is_empty() || name.chars().count() > 128 {
        return Err(format!("Рядок {n}: назва товару — від 1 до 128 знаків."));
    }
    let price_kop = parse_fixed(price, 2)
        .filter(|p| *p > 0)
        .ok_or_else(|| format!("Рядок {n}: ціна — сума в гривнях, наприклад 12,50."))?;
    let qty_milli = parse_fixed(if qty.is_empty() { "1" } else { qty }, 3)
        .filter(|q| *q > 0)
        .ok_or_else(|| format!("Рядок {n}: кількість — число, до трьох знаків після коми."))?;
    let typed_code = if code.is_empty() {
        None
    } else {
        Some(
            code.parse::<u64>()
                .map_err(|_| format!("Рядок {n}: код товару — лише цифри."))?,
        )
    };
    let group: i64 = field(form, &format!("group_{i}"))
        .parse()
        .ok()
        .filter(|g| tax_values.contains(g))
        .ok_or_else(|| format!("Рядок {n}: оберіть податкову групу."))?;
    let uktzed: String = uktzed.chars().filter(|c| !c.is_whitespace()).collect();
    if !uktzed.is_empty()
        && (!(4..=10).contains(&uktzed.len()) || !uktzed.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!("Рядок {n}: код УКТЗЕД — від 4 до 10 цифр."));
    }
    // How many stamps a line carries is the ingress's rule, under the register's setting (sale
    // by whole bottles only) — `convert::excise_stamp_refusal`, not a rule of this form.
    let stamps = parse_stamps(stamps).map_err(|m| format!("Рядок {n}: {m}"))?;
    line_sum_kop(price_kop, qty_milli).ok_or_else(|| format!("Рядок {n}: завелика сума."))?;
    Ok(Some(FiscalLine {
        name: name.to_string(),
        uktzed: (!uktzed.is_empty()).then_some(uktzed),
        quantity_milli: qty_milli,
        price_kopecks: price_kop,
        tax_group_1: u8::try_from(group).map_err(|_| format!("Рядок {n}: податкова група."))?,
        tax_group_2: 0,
        article_code: Some(code_for(name, typed_code, recent)),
        discount: None,
        excise_stamps: stamps,
        barcode: (!barcode.is_empty()).then(|| barcode.to_string()),
    }))
}

/// The payment a register's form number stands for — the shape 1C sends: the four forms every
/// register has by their names, any other by its number.
fn payment(pay_index: i64, amount_kop: u64) -> Option<CanonicalPayment> {
    let (kind, form_index) = match pay_index {
        1 => (PaymentKind::Cash, None),
        2 => (PaymentKind::Cashless1, None),
        3 => (PaymentKind::Cashless2, None),
        4 => (PaymentKind::Cashless3, None),
        n => (PaymentKind::Form, Some(u8::try_from(n).ok()?)),
    };
    Some(CanonicalPayment {
        kind,
        amount_kopecks: amount_kop,
        form_index,
        acquirer_slip: None,
    })
}

fn chosen_payment(
    form: &HashMap<String, String>,
    ctx: &ConsoleCtx,
    amount_kop: u64,
) -> Result<CanonicalPayment, String> {
    field(form, "pay")
        .parse::<i64>()
        .ok()
        .filter(|p| ctx.pay_forms.iter().any(|f| f.0 == *p))
        .and_then(|p| payment(p, amount_kop))
        .ok_or_else(|| "Оберіть форму оплати.".to_string())
}

/// Is the payment form chosen on `form` a cash one?
fn pays_cash(form: &HashMap<String, String>, ctx: &ConsoleCtx) -> bool {
    field(form, "pay")
        .parse::<i64>()
        .ok()
        .and_then(|p| ctx.pay_forms.iter().find(|f| f.0 == p))
        .is_some_and(|f| f.2)
}

/// Whether a cash receipt of `total` is rounded, and by which rule — the one place that decides
/// it (`pay_select` tells the cashier the register's rule). A sale given back whole that was
/// rounded (`sold_with`) — by what it was, whatever the setting: what was paid is given back. Any
/// other receipt — by the register's setting. `None` — nothing to round, or a total the rule would
/// take to nothing (it is issued unrounded).
fn cash_receipt_rounding(
    mode: CashRoundingMode,
    total: u64,
    sold_with: Option<i64>,
) -> Option<i64> {
    if sold_with.is_some() {
        return sold_with;
    }
    let goods = i64::try_from(total).ok()?;
    let rounding = match mode {
        CashRoundingMode::Ten => ten_rounding_kop(goods),
        CashRoundingMode::Fifty => table_rounding_kop(goods),
        CashRoundingMode::None => return None,
    };
    (rounding != 0 && goods.checked_add(rounding)? > 0).then_some(rounding)
}

/// What the sale `o` was rounded by, when `lines` give back the whole of it.
fn rounding_given_back(o: &Original, lines: &[FiscalLine]) -> Option<i64> {
    // `return_lines` goes over the sale's items in order and leaves out those not returned.
    let whole = lines.len() == o.sale.items.len()
        && lines
            .iter()
            .zip(&o.sale.items)
            .all(|(l, it)| i64::try_from(l.quantity_milli) == Ok(it.quantity_thousandths));
    whole
        .then(|| cash_rounding_of(&o.doc.payload_json))
        .flatten()
        .map(|r| r.rounding_kop)
}

/// What is owed for goods of `total` after `rounding`.
fn owed(total: u64, rounding: Option<i64>) -> u64 {
    total.saturating_add_signed(rounding.unwrap_or(0))
}

/// What a sale's cash leg carries: what is owed, or — with «Отримано готівкою» filled — what the
/// customer handed over (the write path derives the change from it). Less than is owed is refused
/// here: an ordinary typo, not worth a trip to the write path.
fn cash_leg_amount(
    form: &HashMap<String, String>,
    total: u64,
    rounding: Option<i64>,
) -> Result<u64, String> {
    let owed = owed(total, rounding);
    let received = field(form, "received");
    if received.is_empty() {
        return Ok(owed);
    }
    let received = parse_fixed(received, 2).ok_or_else(|| {
        "Отримано готівкою — сума в гривнях, наприклад 500 або 120,50.".to_string()
    })?;
    if received < owed {
        let what = match rounding {
            Some(_) => "до сплати після заокруглення",
            None => "сума чека",
        };
        return Err(format!(
            "Отримано готівкою менше, ніж {what} ({}).",
            money(i64::try_from(owed).unwrap_or(i64::MAX))
        ));
    }
    Ok(received)
}

/// An item of a stored sale (the converted payload `fiscal_documents.payload_json` holds).
#[derive(Debug, Clone, serde::Deserialize)]
struct StoredItem {
    code: String,
    name: String,
    price_kop: i64,
    quantity_thousandths: i64,
    #[serde(default)]
    barcode: Option<String>,
    #[serde(default)]
    uktzed: Option<String>,
    #[serde(default)]
    tax_group_1: Option<i64>,
    #[serde(default)]
    tax_group_2: Option<i64>,
    #[serde(default)]
    excise_stamps: Vec<String>,
    #[serde(default)]
    adjustments: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct StoredPayment {
    name: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct StoredSale {
    #[serde(default)]
    items: Vec<StoredItem>,
    #[serde(default)]
    payments: Vec<StoredPayment>,
    #[serde(default)]
    check_level_adjustments: Vec<serde_json::Value>,
}

/// The sale a return is made against: the document and its items.
struct Original {
    doc: DocumentView,
    /// The number printed on it — the reference the return sends (`return_check_number`).
    number: String,
    sale: StoredSale,
}

/// Why a sale cannot be returned from the console (it can from the point-of-sale program).
fn original_refusal(o: &Original) -> Option<&'static str> {
    if o.sale.items.is_empty() {
        return Some("У чеку немає товарів.");
    }
    if !o.sale.check_level_adjustments.is_empty()
        || o.sale.items.iter().any(|i| !i.adjustments.is_empty())
    {
        return Some(
            "Чек зі знижкою чи націнкою консоль не повертає — зробіть повернення з касової програми.",
        );
    }
    if o.sale
        .items
        .iter()
        .any(|i| i.tax_group_2.is_some_and(|g| g != 0))
    {
        return Some(
            "Чек із двома податковими групами в рядку консоль не повертає — зробіть повернення з \
             касової програми.",
        );
    }
    None
}

async fn find_original(
    st: &AdminUiState,
    fiscal_number: &str,
    number: &str,
) -> Result<Option<Original>, sqlx::Error> {
    let number = number.trim();
    if number.is_empty() {
        return Ok(None);
    }
    let Some(doc) =
        register_views::issued_sale_by_number(&st.inner.main, fiscal_number, number).await?
    else {
        return Ok(None);
    };
    let Ok(sale) = serde_json::from_str::<StoredSale>(&doc.payload_json) else {
        return Ok(None);
    };
    let number = doc
        .server_fiscal_no
        .clone()
        .or_else(|| doc.offline_code.clone())
        .unwrap_or_else(|| number.to_string());
    Ok(Some(Original { doc, number, sale }))
}

/// The return's lines: the original's own lines with the quantities chosen on the form.
fn return_lines(form: &HashMap<String, String>, o: &Original) -> Result<Vec<FiscalLine>, String> {
    let mut lines = Vec::new();
    for (i, it) in o.sale.items.iter().enumerate() {
        let n = i + 1;
        let raw = field(form, &format!("rqty_{i}"));
        let qty = if raw.is_empty() {
            0
        } else {
            parse_fixed(raw, 3).ok_or_else(|| {
                format!("Рядок {n}: кількість — число, до трьох знаків після коми.")
            })?
        };
        if qty == 0 {
            continue;
        }
        let sold = u64::try_from(it.quantity_thousandths).unwrap_or(0);
        if qty > sold {
            return Err(format!(
                "Рядок {n}: повернути можна не більше, ніж продано ({}).",
                format_qty(it.quantity_thousandths)
            ));
        }
        // A part of a line with excise stamps carries the line's stamps; whether that is accepted
        // is the ingress's rule under the register's setting (by whole bottles only: refused).
        lines.push(FiscalLine {
            name: it.name.clone(),
            uktzed: it.uktzed.clone(),
            quantity_milli: qty,
            price_kopecks: u64::try_from(it.price_kop).map_err(|_| "Ціна в чеку.".to_string())?,
            tax_group_1: it
                .tax_group_1
                .and_then(|g| u8::try_from(g).ok())
                .unwrap_or(0),
            tax_group_2: 0,
            // The code the sale carries, a text one included.
            article_code: Some(ArticleCode::of_stored(&it.code)),
            discount: None,
            excise_stamps: it.excise_stamps.clone(),
            barcode: it.barcode.clone(),
        });
    }
    if lines.is_empty() {
        return Err("Вкажіть, скільки повернути хоча б по одному рядку.".into());
    }
    Ok(lines)
}

/// What a form builds, before the cashier and the key are put on it.
async fn build_payload(
    st: &AdminUiState,
    fiscal_number: &str,
    op: ConsoleOp,
    form: &HashMap<String, String>,
    ctx: &ConsoleCtx,
) -> Result<(ReceiptPayload, Option<String>), String> {
    let mut p = ReceiptPayload::default();
    match op {
        ConsoleOp::OpenShift | ConsoleOp::XReport | ConsoleOp::ZReport => {}
        ConsoleOp::Sale => {
            let tax_values: Vec<i64> = ctx.tax_options.iter().map(|t| t.0).collect();
            for i in 0..SALE_LINES {
                if let Some(l) = parse_sale_line(form, i, &tax_values, &ctx.recent)? {
                    p.goods.push(l);
                }
            }
            if p.goods.is_empty() {
                return Err("Додайте хоча б один товар.".into());
            }
            let total = total_of(&p.goods)?;
            let paid = if pays_cash(form, ctx) {
                p.cash_rounding_kopecks = cash_receipt_rounding(ctx.cash_rounding, total, None);
                cash_leg_amount(form, total, p.cash_rounding_kopecks)?
            } else {
                total
            };
            p.payments.push(chosen_payment(form, ctx, paid)?);
            p.totals.sale_kopecks = total;
        }
        ConsoleOp::Return => {
            let o = match find_original(st, fiscal_number, field(form, "chek")).await {
                Ok(Some(o)) => o,
                Ok(None) => return Err("Продаж із таким номером у цій касі не знайдено.".into()),
                Err(e) => {
                    tracing::error!(target: "prro::admin_ui", error = %e, "console: original sale");
                    return Err("Не вдалося прочитати чек — подробиці в журналі служби.".into());
                }
            };
            if let Some(why) = original_refusal(&o) {
                return Err(why.into());
            }
            p.direction = ReceiptDirection::Return;
            p.goods = return_lines(form, &o)?;
            let total = total_of(&p.goods)?;
            if pays_cash(form, ctx) {
                let sold_with = rounding_given_back(&o, &p.goods);
                p.cash_rounding_kopecks =
                    cash_receipt_rounding(ctx.cash_rounding, total, sold_with);
            }
            let paid = owed(total, p.cash_rounding_kopecks);
            p.payments.push(chosen_payment(form, ctx, paid)?);
            p.totals.return_kopecks = total;
            return Ok((p, Some(o.number)));
        }
        ConsoleOp::ServiceIn | ConsoleOp::ServiceOut => {
            let amount = parse_fixed(field(form, "amount"), 2)
                .filter(|a| *a > 0)
                .ok_or_else(|| "Сума — у гривнях, наприклад 500 або 120,50.".to_string())?;
            if op == ConsoleOp::ServiceIn {
                p.totals = Totals {
                    sale_kopecks: amount,
                    return_kopecks: 0,
                };
            } else {
                p.totals = Totals {
                    sale_kopecks: 0,
                    return_kopecks: amount,
                };
            }
        }
    }
    Ok((p, None))
}

fn total_of(lines: &[FiscalLine]) -> Result<u64, String> {
    lines.iter().try_fold(0u64, |acc, l| {
        line_sum_kop(l.price_kopecks, l.quantity_milli)
            .and_then(|s| acc.checked_add(s))
            .ok_or_else(|| "Завелика сума чека.".to_string())
    })
}

// ───────────────────────────── context ─────────────────────────────

/// A cashier of the register, as the console offers them.
struct Cashier {
    id: String,
    name: String,
    senior: bool,
    default_pin: bool,
}

/// A recently sold good, suggested on the sale form.
#[derive(Debug, Clone)]
struct RecentGood {
    name: String,
    code: String,
    price_kop: i64,
    group: Option<i64>,
    uktzed: Option<String>,
    barcode: Option<String>,
}

/// What the console needs for one register.
struct ConsoleCtx {
    write_path: Arc<dyn WritePathEntry>,
    /// The register's REST listener's driver id — what the point-of-sale program's requests
    /// carry, and what the tax-group numbers are read with.
    driver_id: DriverId,
    cashiers: Vec<Cashier>,
    /// Active payment forms: (number, name, cash).
    pay_forms: Vec<(i64, String, bool)>,
    /// Tax-group choices: (the number a request carries, its label).
    tax_options: Vec<(i64, String)>,
    recent: Vec<RecentGood>,
    /// How the register rounds a cash receipt of the console.
    cash_rounding: CashRoundingMode,
}

/// The console cannot serve this register: why, in Ukrainian.
enum Unavailable {
    Page(Response),
    Text(String),
}

async fn load_ctx(
    st: &AdminUiState,
    s: &AdminSettings,
    fiscal_number: &str,
) -> Result<ConsoleCtx, Unavailable> {
    let Some(write_path) = st.inner.console.clone() else {
        return Err(Unavailable::Text(
            "Каса-консоль працює лише в адмінці запущеної служби шлюзу.".into(),
        ));
    };
    match fiscal_number_config::get(&st.inner.main, fiscal_number).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return Err(Unavailable::Text(format!(
                "Каси {fiscal_number} у шлюзі немає."
            )))
        }
        Err(e) => {
            return Err(Unavailable::Page(internal_error(
                "fiscal_number_config",
                &e,
            )))
        }
    }
    let listeners = crate::runtime::page_listeners::load(&s.config, &st.inner.main)
        .await
        .map_err(|e| Unavailable::Page(internal_error("register_listeners", &e)))?;
    let Some(listener) = listeners.rest_for(fiscal_number) else {
        return Err(Unavailable::Text(
            "Каса-консоль надсилає документи тим самим шляхом, що й касова програма, а в цієї \
             каси немає слухача REST. Створіть його на сторінці «Налаштування каси», розділ \
             «Слухач» — він діятиме одразу."
                .into(),
        ));
    };
    let driver_id = DriverId::new(&listener.cfg.driver_id).map_err(|e| {
        tracing::error!(target: "prro::admin_ui", error = %e, "console: driver id");
        Unavailable::Text("Ідентифікатор слухача REST цієї каси недійсний.".into())
    })?;
    let secure = &st.inner.secure;
    let ops = operators::list_all(secure)
        .await
        .map_err(|e| Unavailable::Page(internal_error("operators", &e)))?;
    let roles = cashier_roles::list(&st.inner.main, fiscal_number)
        .await
        .map_err(|e| Unavailable::Page(internal_error("cashier_roles", &e)))?;
    let mut cashiers = Vec::new();
    for o in ops
        .into_iter()
        .filter(|o| o.is_active && o.fiscal_number == fiscal_number)
    {
        let default_pin = pin::default_in_force(secure, UiRole::Cashier, &o.operator_id)
            .await
            .map_err(|e| Unavailable::Page(internal_error("ui_credentials", &e)))?;
        cashiers.push(Cashier {
            senior: roles
                .iter()
                .any(|r| r.cashier_id == o.operator_id && r.senior),
            id: o.operator_id,
            name: o.name,
            default_pin,
        });
    }
    let pay_forms = crate::admin_w4_z0::list_payment_methods(secure, fiscal_number)
        .await
        .map_err(|e| Unavailable::Page(internal_error("payment_methods", &e)))?
        .into_iter()
        .filter(|p| p.is_active)
        .map(|p| (p.pay_index, p.name, p.iscash))
        .collect();
    let groups = crate::admin_w4_z0::list_tax_groups(secure, fiscal_number)
        .await
        .map_err(|e| Unavailable::Page(internal_error("tax_groups", &e)))?;
    let mappings = driver_tax_mapping::list_active_for_driver(secure, driver_id.as_str())
        .await
        .map_err(|e| Unavailable::Page(internal_error("driver_tax_mapping", &e)))?;
    let label = |tx: i64| {
        groups
            .iter()
            .find(|g| g.tx_num == tx && g.is_active)
            .map(|g| {
                format!(
                    "{} — ПДВ {}%",
                    g.letter,
                    g.txpr.to_string().replace('.', ",")
                )
            })
    };
    // The number a request carries is the point-of-sale program's own when the listener maps
    // its numbers (the write path translates them); else the register's group number itself.
    let tax_options: Vec<(i64, String)> = if mappings.is_empty() {
        groups
            .iter()
            .filter(|g| g.is_active)
            .filter_map(|g| label(g.tx_num).map(|l| (g.tx_num, l)))
            .collect()
    } else {
        mappings
            .iter()
            .filter_map(|m| label(m.canonical_tx_num).map(|l| (m.driver_number, l)))
            .collect()
    };
    let recent = recent_goods(st, fiscal_number).await;
    let cash_rounding = cash_rounding_settings::get(&st.inner.main, fiscal_number)
        .await
        .map_err(|e| Unavailable::Page(internal_error("cash_rounding_settings", &e)))?;
    Ok(ConsoleCtx {
        write_path,
        driver_id,
        cashiers,
        pay_forms,
        tax_options,
        recent,
        cash_rounding,
    })
}

async fn recent_goods(st: &AdminUiState, fiscal_number: &str) -> Vec<RecentGood> {
    let payloads =
        match register_views::recent_sale_payloads(&st.inner.main, fiscal_number, RECENT_SALES)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(target: "prro::admin_ui", error = %e, "console: recent goods");
                return Vec::new();
            }
        };
    let mut out: Vec<RecentGood> = Vec::new();
    for p in payloads {
        let Ok(sale) = serde_json::from_str::<StoredSale>(&p) else {
            continue;
        };
        for it in sale.items {
            if out.len() >= RECENT_GOODS {
                return out;
            }
            if out.iter().any(|g| g.name == it.name) {
                continue;
            }
            out.push(RecentGood {
                name: it.name,
                code: it.code,
                price_kop: it.price_kop,
                group: it.tax_group_1,
                uktzed: it.uktzed,
                barcode: it.barcode,
            });
        }
    }
    out
}

// ───────────────────────────── rendering ─────────────────────────────

/// What one page draws besides the forms: a message, a result, and the posted form to redraw.
#[derive(Default)]
struct Flash {
    message: Option<(String, Tone)>,
    result: Option<String>,
    /// The form to redraw with what was posted, and the key to keep (nothing reached the inbox).
    redraw: Option<(ConsoleOp, String)>,
    posted: HashMap<String, String>,
    /// The sale a return form is drawn for.
    original: Option<Original>,
    status: Option<StatusCode>,
}

fn base(fiscal_number: &str) -> String {
    format!("/kasa/{}/konsol", esc(fiscal_number))
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
        esc(name),
        esc(value)
    )
}

/// The cashier and PIN fields every POST form carries.
fn who_fields(ctx: &ConsoleCtx, selected: &str, op: &str) -> String {
    let mut s = format!(
        "<div><label for=\"c-{op}\">Касир</label><select id=\"c-{op}\" name=\"cashier\" required>"
    );
    for c in &ctx.cashiers {
        s.push_str(&format!(
            "<option value=\"{v}\"{sel}>{n} ({v}){senior}</option>",
            v = esc(&c.id),
            sel = if c.id == selected { " selected" } else { "" },
            n = esc(&c.name),
            senior = if c.senior {
                " — старший касир"
            } else {
                ""
            },
        ));
    }
    s.push_str(&format!(
        "</select></div><div><label for=\"p-{op}\">PIN касира</label>\
         <input id=\"p-{op}\" name=\"cashier_pin\" type=\"password\" inputmode=\"numeric\" \
         autocomplete=\"off\" required></div>"
    ));
    s
}

fn form_open(fiscal_number: &str, op: ConsoleOp, csrf: &str, key: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{}/{}\" class=\"row-form\">{}{}",
        base(fiscal_number),
        op.path(),
        hidden("csrf", csrf),
        hidden("idem", key)
    )
}

/// The payment forms of a sale or a return and, where cash is one of them, the line on how cash
/// is rounded.
fn pay_select(ctx: &ConsoleCtx, selected: Option<i64>, op: &str) -> String {
    let mut s = format!("<div><label for=\"pay-{op}\">Форма оплати</label><select id=\"pay-{op}\" name=\"pay\" required>");
    for (i, name, cash) in &ctx.pay_forms {
        s.push_str(&format!(
            "<option value=\"{i}\"{}>{} {}</option>",
            if Some(*i) == selected {
                " selected"
            } else {
                ""
            },
            esc(name),
            if *cash {
                "(готівка)"
            } else {
                "(безготівкова)"
            }
        ));
    }
    s.push_str("</select></div>");
    if ctx.pay_forms.iter().any(|f| f.2) {
        s.push_str(&format!(
            "<p class=\"small wide\" id=\"rounding-{op}\">{} (налаштування каси).</p>",
            match ctx.cash_rounding {
                CashRoundingMode::Ten => "Готівка заокруглюється до 10 копійок",
                CashRoundingMode::Fifty => "Готівка заокруглюється до 50 копійок",
                CashRoundingMode::None => "Готівка не заокруглюється",
            }
        ));
    }
    s
}

fn tax_select(ctx: &ConsoleCtx, name: &str, selected: Option<i64>) -> String {
    let mut s = format!("<select name=\"{}\">", esc(name));
    for (v, label) in &ctx.tax_options {
        s.push_str(&format!(
            "<option value=\"{v}\"{}>{}</option>",
            if Some(*v) == selected {
                " selected"
            } else {
                ""
            },
            esc(label)
        ));
    }
    s.push_str("</select>");
    s
}

fn sale_form(
    fiscal_number: &str,
    csrf: &str,
    key: &str,
    ctx: &ConsoleCtx,
    posted: &HashMap<String, String>,
    cashier: &str,
) -> String {
    let v = |k: String| esc(field(posted, &k));
    let mut s = form_open(fiscal_number, ConsoleOp::Sale, csrf, key);
    s.push_str(
        "<div class=\"table-wrap wide\"><table class=\"lines\"><thead><tr><th>Назва</th>\
         <th>Код</th><th>Ціна, грн</th><th>Кількість</th><th>Податкова група</th><th>УКТЗЕД</th>\
         <th>Штрихкод</th><th>Акцизні марки (одна на одиницю)</th></tr></thead><tbody>",
    );
    for i in 0..SALE_LINES {
        let group = field(posted, &format!("group_{i}")).parse().ok();
        s.push_str(&format!(
            "<tr><td><input name=\"name_{i}\" list=\"recent-goods\" value=\"{}\"></td>\
             <td><input name=\"code_{i}\" inputmode=\"numeric\" size=\"8\" value=\"{}\"></td>\
             <td><input name=\"price_{i}\" inputmode=\"decimal\" size=\"8\" value=\"{}\"></td>\
             <td><input name=\"qty_{i}\" inputmode=\"decimal\" size=\"5\" value=\"{}\"></td>\
             <td>{}</td>\
             <td><input name=\"uktzed_{i}\" inputmode=\"numeric\" size=\"10\" value=\"{}\"></td>\
             <td><input name=\"barcode_{i}\" size=\"14\" value=\"{}\"></td>\
             <td><input name=\"stamps_{i}\" value=\"{}\"></td></tr>",
            v(format!("name_{i}")),
            v(format!("code_{i}")),
            v(format!("price_{i}")),
            v(format!("qty_{i}")),
            tax_select(ctx, &format!("group_{i}"), group),
            v(format!("uktzed_{i}")),
            v(format!("barcode_{i}")),
            v(format!("stamps_{i}")),
        ));
    }
    s.push_str("</tbody></table></div>");
    s.push_str(&pay_select(ctx, field(posted, "pay").parse().ok(), "sale"));
    let has_cash = ctx.pay_forms.iter().any(|f| f.2);
    if has_cash {
        s.push_str(&format!(
            "<div><label for=\"rcv-sale\">Отримано готівкою, грн</label><input id=\"rcv-sale\" \
             name=\"received\" inputmode=\"decimal\" size=\"8\" value=\"{}\"></div>",
            v("received".to_string())
        ));
    }
    s.push_str(&who_fields(ctx, cashier, "sale"));
    s.push_str("<div><button type=\"submit\">Видати чек</button></div></form>");
    s.push_str(
        "<p class=\"small\">Кількість порожня — 1. Код порожній — береться код цього товару з \
         нещодавнього чека, інакше складається з назви. Суму чека рахує шлюз так само, як для \
         касової програми.",
    );
    if has_cash {
        s.push_str(
            " «Отримано готівкою» — скільки дав покупець, якщо платить готівкою: решту рахує \
             шлюз. Порожнє — без решти; для безготівкової оплати не враховується.",
        );
    }
    s.push_str("</p>");
    if !ctx.recent.is_empty() {
        s.push_str("<datalist id=\"recent-goods\">");
        for g in &ctx.recent {
            s.push_str(&format!("<option value=\"{}\">", esc(&g.name)));
        }
        s.push_str("</datalist>");
    }
    s
}

fn return_form(
    fiscal_number: &str,
    csrf: &str,
    key: &str,
    ctx: &ConsoleCtx,
    o: &Original,
    posted: &HashMap<String, String>,
    cashier: &str,
) -> String {
    let mut s = format!(
        "<p>Чек № {} (фіскальний номер <span class=\"mono\">{}</span>), сума {}.</p>",
        o.doc.lnd,
        esc(&o.number),
        o.doc
            .total_sum_kop
            .map(money)
            .map(|m| esc(&m))
            .unwrap_or_default()
    );
    if let Some(why) = original_refusal(o) {
        s.push_str(&notice(why, Tone::Bad));
        return s;
    }
    s.push_str(&form_open(fiscal_number, ConsoleOp::Return, csrf, key));
    s.push_str(&hidden("chek", &o.number));
    s.push_str(
        "<div class=\"table-wrap wide\"><table><thead><tr><th>Товар</th>\
         <th class=\"num\">Ціна</th><th class=\"num\">Продано</th><th>Повернути</th></tr></thead><tbody>",
    );
    for (i, it) in o.sale.items.iter().enumerate() {
        let key = format!("rqty_{i}");
        let value = posted
            .get(&key)
            .cloned()
            .unwrap_or_else(|| format_qty(it.quantity_thousandths));
        s.push_str(&format!(
            "<tr><td>{}{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td>\
             <td><input name=\"{key}\" inputmode=\"decimal\" size=\"6\" value=\"{}\"></td></tr>",
            esc(&it.name),
            if it.excise_stamps.is_empty() {
                String::new()
            } else {
                format!(
                    " <span class=\"small\">(акцизних марок: {})</span>",
                    it.excise_stamps.len()
                )
            },
            esc(&money(it.price_kop)),
            esc(&format_qty(it.quantity_thousandths)),
            esc(&value),
        ));
    }
    s.push_str("</tbody></table></div>");
    let default_pay = field(posted, "pay").parse().ok().or_else(|| {
        o.sale
            .payments
            .first()
            .and_then(|p| ctx.pay_forms.iter().find(|f| f.1 == p.name).map(|f| f.0))
    });
    s.push_str(&pay_select(ctx, default_pay, "ret"));
    s.push_str(&who_fields(ctx, cashier, "ret"));
    s.push_str("<div><button type=\"submit\">Видати чек повернення</button></div></form>");
    s
}

#[allow(clippy::too_many_arguments)]
fn simple_form(
    fiscal_number: &str,
    op: ConsoleOp,
    csrf: &str,
    key: &str,
    ctx: &ConsoleCtx,
    cashier: &str,
    amount: Option<&str>,
    button: &str,
) -> String {
    let mut s = form_open(fiscal_number, op, csrf, key);
    if let Some(a) = amount {
        s.push_str(&format!(
            "<div><label for=\"a-{p}\">Сума, грн</label><input id=\"a-{p}\" name=\"amount\" \
             inputmode=\"decimal\" value=\"{}\" required></div>",
            esc(a),
            p = op.path()
        ));
    }
    s.push_str(&who_fields(ctx, cashier, op.path()));
    s.push_str(&format!(
        "<div><button{} type=\"submit\">{}</button></div></form>",
        button_class(op),
        esc(button)
    ));
    s
}

/// The shift's ONE form: the cashier and the PIN once, and a button per operation (open the
/// shift, X report, Z report). Each button posts to its operation's own path (`formaction`)
/// and carries its OWN key — `idem` is the button's value, and only the pressed button is
/// sent — so every operation keeps the key and the replay protection it had with a form of its
/// own; the cashier's PIN still goes with every POST. The form's first button is a disabled,
/// hidden one: Enter in a field sends nothing, an operation is chosen by its button only.
fn shift_form(
    fiscal_number: &str,
    csrf: &str,
    who: &str,
    buttons: [(ConsoleOp, String, &str); 3],
) -> String {
    let mut s = format!(
        "<form method=\"post\" action=\"{}/{}\" class=\"row-form\">{}\
         <button type=\"submit\" disabled hidden tabindex=\"-1\" aria-hidden=\"true\"></button>",
        base(fiscal_number),
        ConsoleOp::OpenShift.path(),
        hidden("csrf", csrf)
    );
    s.push_str(who);
    s.push_str("<div class=\"break\"></div>");
    for (op, key, caption) in buttons {
        s.push_str(&format!(
            "<div><button{} type=\"submit\" formaction=\"{}/{}\" name=\"idem\" value=\"{}\">{}</button></div>",
            button_class(op),
            base(fiscal_number),
            op.path(),
            esc(&key),
            esc(caption)
        ));
    }
    s.push_str("</form>");
    s
}

/// Which folded parts of the console are drawn open — the return, the service cash, the
/// cashier PIN: the return when a sale was found (or a refused return comes back), the service
/// cash when a refused service form comes back with its typing, the PIN when a cashier still
/// has the factory PIN (the warning sends them there). Everything else stays folded.
fn open_parts(found_sale: bool, redrawn: Option<ConsoleOp>, default_pin: bool) -> [bool; 3] {
    [
        found_sale,
        matches!(redrawn, Some(ConsoleOp::ServiceIn | ConsoleOp::ServiceOut)),
        default_pin,
    ]
}

/// The `open` attribute of a folded part.
fn open_attr(open: bool) -> &'static str {
    if open {
        " open"
    } else {
        ""
    }
}

/// The class attribute of an operation's button: the X report and the service cash operations
/// are side actions (outline); opening and closing the shift, a sale and a return are the main
/// action of their group (filled, no class).
fn button_class(op: ConsoleOp) -> &'static str {
    match op {
        ConsoleOp::XReport | ConsoleOp::ServiceIn | ConsoleOp::ServiceOut => " class=\"secondary\"",
        ConsoleOp::OpenShift | ConsoleOp::ZReport | ConsoleOp::Sale | ConsoleOp::Return => "",
    }
}

async fn render(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
    ctx: &ConsoleCtx,
    flash: Flash,
) -> Response {
    let f = esc(fiscal_number);
    let csrf = &sess.csrf;
    let cashier = field(&flash.posted, "cashier").to_string();
    let key_for = |op: ConsoleOp| match &flash.redraw {
        Some((o, k)) if *o == op => k.clone(),
        _ => new_idempotency_key(),
    };
    let posted_for = |op: ConsoleOp| match &flash.redraw {
        Some((o, _)) if *o == op => flash.posted.clone(),
        _ => HashMap::new(),
    };
    let mut body = format!(
        "{}<h1>Каса-консоль</h1>",
        html::register_head(fiscal_number, RegisterTab::Console)
    );
    match node_state::get(&st.inner.main, fiscal_number).await {
        Ok(Some(ns)) => {
            let (mw, mt) =
                glossary::node_mode(ns.mode.as_str()).unwrap_or(("невідомий режим", Tone::Warn));
            let (sw, stt) = glossary::shift_state(ns.shift_state.as_str())
                .unwrap_or(("невідомий стан зміни", Tone::Warn));
            body.push_str(&format!(
                "<p>Каса: {} Зміна: {}</p>",
                badge(mw, mt),
                badge(sw, stt)
            ));
            // Shifts closed offline and not yet delivered, after which the next shift was
            // opened (design "a new shift during a long outage") — only when there are any.
            match crate::db::repositories::shifts::detached_for_fn(&st.inner.main, fiscal_number)
                .await
            {
                Ok(detached) => body.push_str(&super::pages::detached_shifts_line(
                    i64::try_from(detached.len()).unwrap_or(i64::MAX),
                    "<p>",
                    "</p>",
                )),
                Err(e) => return internal_error("shifts", &e),
            }
        }
        Ok(None) => body.push_str("<p class=\"small\">Каса ще не має робочого стану.</p>"),
        Err(e) => return internal_error("node_state", &e),
    }
    body.push_str(&format!(
        "<p class=\"small\">Для роботи, коли касова програма не відповідає. Документи йдуть тим \
         самим шляхом і за тими самими правилами, що й запити касової програми.</p>\
         <details class=\"fold\"><summary>Друк</summary><p class=\"small\" id=\"print-menu\">\
         <a href=\"/kasa/{f}/druk/ostannii\" target=\"_blank\">останній чек</a> · \
         <a href=\"/kasa/{f}/druk/ostannii-z\" target=\"_blank\">останній Z-звіт</a> · \
         <a href=\"/kasa/{f}/druk/x\" target=\"_blank\">X-звіт зміни</a></p></details>"
    ));
    let on_default: Vec<&Cashier> = ctx.cashiers.iter().filter(|c| c.default_pin).collect();
    let [return_open, service_open, pin_open] = open_parts(
        flash.original.is_some(),
        flash.redraw.as_ref().map(|(op, _)| *op),
        !on_default.is_empty(),
    );
    if !on_default.is_empty() {
        body.push_str(&format!(
            "<div class=\"banner warn\" role=\"alert\"><strong>Увага: заводський PIN касира ({DEFAULT_PIN}) \
             ще діє</strong> для: {}. Змініть його внизу сторінки.</div>",
            esc(&on_default
                .iter()
                .map(|c| format!("{} ({})", c.name, c.id))
                .collect::<Vec<_>>()
                .join(", "))
        ));
    }
    if ctx.cashiers.is_empty() {
        body.push_str(&notice(
            "У каси немає жодного касира — додайте касира на сторінці каси.",
            Tone::Bad,
        ));
    }
    if let Some((m, tone)) = &flash.message {
        body.push_str(&notice(m, *tone));
    }
    if let Some(r) = &flash.result {
        body.push_str(r);
    }

    body.push_str("<h2>Зміна</h2><div class=\"card\">");
    body.push_str(&shift_form(
        fiscal_number,
        csrf,
        &who_fields(ctx, &cashier, "shift"),
        [
            (
                ConsoleOp::OpenShift,
                key_for(ConsoleOp::OpenShift),
                "Відкрити зміну",
            ),
            (ConsoleOp::XReport, key_for(ConsoleOp::XReport), "X-звіт"),
            (
                ConsoleOp::ZReport,
                key_for(ConsoleOp::ZReport),
                "Z-звіт — закрити зміну",
            ),
        ],
    ));
    body.push_str(
        "<p class=\"small\">Продає, повертає, проводить службове внесення чи видачу касир, який \
         відкрив зміну. Закрити зміну (Z) може він або старший касир.</p></div>",
    );

    body.push_str("<h2>Продаж</h2><div class=\"card\">");
    body.push_str(&sale_form(
        fiscal_number,
        csrf,
        &key_for(ConsoleOp::Sale),
        ctx,
        &posted_for(ConsoleOp::Sale),
        &cashier,
    ));
    body.push_str("</div>");

    body.push_str(&format!(
        "<details class=\"card\"{}><summary><h2>Повернення</h2></summary>\
         <form method=\"get\" action=\"{}\" class=\"row-form\">\
         <div><label for=\"chek\">Фіскальний номер чека продажу (або офлайн-код)</label>\
         <input id=\"chek\" name=\"chek\" value=\"{}\" required></div>\
         <div><button class=\"secondary\" type=\"submit\">Знайти чек</button></div></form>",
        open_attr(return_open),
        base(fiscal_number),
        esc(flash
            .original
            .as_ref()
            .map(|o| o.number.as_str())
            .unwrap_or(""))
    ));
    if let Some(o) = &flash.original {
        body.push_str(&return_form(
            fiscal_number,
            csrf,
            &key_for(ConsoleOp::Return),
            ctx,
            o,
            &posted_for(ConsoleOp::Return),
            &cashier,
        ));
    }
    body.push_str("</details>");

    body.push_str(&format!(
        "<details class=\"card\"{}><summary><h2>Службові операції</h2></summary>",
        open_attr(service_open)
    ));
    let amount = |op: ConsoleOp| field(&posted_for(op), "amount").to_string();
    body.push_str(&simple_form(
        fiscal_number,
        ConsoleOp::ServiceIn,
        csrf,
        &key_for(ConsoleOp::ServiceIn),
        ctx,
        &cashier,
        Some(&amount(ConsoleOp::ServiceIn)),
        "Службове внесення",
    ));
    body.push_str(&simple_form(
        fiscal_number,
        ConsoleOp::ServiceOut,
        csrf,
        &key_for(ConsoleOp::ServiceOut),
        ctx,
        &cashier,
        Some(&amount(ConsoleOp::ServiceOut)),
        "Службова видача",
    ));
    body.push_str("</details>");

    if !ctx.recent.is_empty() {
        body.push_str(
            "<details class=\"card\"><summary><h2>Нещодавні товари</h2></summary>\
             <div class=\"table-wrap\"><table><thead><tr><th>Назва</th>\
             <th>Код</th><th class=\"num\">Ціна</th><th>Група</th><th>УКТЗЕД</th><th>Штрихкод</th></tr></thead><tbody>",
        );
        for g in &ctx.recent {
            body.push_str(&format!(
                "<tr><td>{}</td><td class=\"mono\">{}</td><td class=\"num\">{}</td><td>{}</td><td class=\"mono\">{}</td><td class=\"mono\">{}</td></tr>",
                esc(&g.name),
                esc(&g.code),
                esc(&money(g.price_kop)),
                g.group.map(|x| x.to_string()).unwrap_or_default(),
                esc(g.uktzed.as_deref().unwrap_or("")),
                esc(g.barcode.as_deref().unwrap_or("")),
            ));
        }
        body.push_str("</tbody></table></div></details>");
    }

    body.push_str(&format!(
        "<details class=\"card\"{}><summary><h2>PIN касира</h2></summary>\
         <form method=\"post\" action=\"{}/pin-kasyra\" class=\"row-form\">{}\
         <div><label for=\"pc\">Касир</label><select id=\"pc\" name=\"cashier\">{}</select></div>\
         <div><label for=\"pcur\">Поточний PIN</label><input id=\"pcur\" name=\"current\" type=\"password\" inputmode=\"numeric\" autocomplete=\"off\" required></div>\
         <div><label for=\"pnew\">Новий PIN (4–12 цифр)</label><input id=\"pnew\" name=\"new\" type=\"password\" inputmode=\"numeric\" autocomplete=\"off\" required></div>\
         <div><label for=\"prep\">Повторіть новий PIN</label><input id=\"prep\" name=\"confirm\" type=\"password\" inputmode=\"numeric\" autocomplete=\"off\" required></div>\
         <div><button class=\"secondary\" type=\"submit\">Змінити PIN</button></div></form>\
         <p class=\"small\">PIN належить касирові, а не касі: той самий PIN діє на всіх касах, де він працює.</p></details>",
        open_attr(pin_open),
        base(fiscal_number),
        hidden("csrf", csrf),
        ctx.cashiers
            .iter()
            .map(|c| format!(
                "<option value=\"{v}\"{sel}>{} ({v})</option>",
                esc(&c.name),
                v = esc(&c.id),
                sel = if c.id == cashier { " selected" } else { "" }
            ))
            .collect::<String>()
    ));

    let mut resp = signed_in_page(
        st,
        sess,
        &format!("Каса-консоль {fiscal_number}"),
        false,
        &body,
    )
    .await;
    if let Some(status) = flash.status {
        if resp.status() == StatusCode::OK {
            *resp.status_mut() = status;
        }
    }
    resp
}

async fn unavailable_page(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
    why: Unavailable,
) -> Response {
    match why {
        Unavailable::Page(r) => r,
        Unavailable::Text(t) => {
            let body = format!(
                "{}<div class=\"card\"><h1>Каса-консоль недоступна</h1><p>{}</p></div>",
                html::register_head(fiscal_number, RegisterTab::Console),
                esc(&t)
            );
            let mut resp = signed_in_page(st, sess, "Каса-консоль недоступна", false, &body).await;
            *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
            resp
        }
    }
}

// ───────────────────────────── handlers ─────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub(super) struct ConsoleQuery {
    chek: Option<String>,
}

/// `GET /kasa/:fn/konsol` (`?chek=<number>` — draw the return form for that sale).
pub(super) async fn page(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    Query(q): Query<ConsoleQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let Some(s) = st.inner.settings.clone() else {
        return unavailable_page(
            &st,
            &sess,
            &fiscal_number,
            Unavailable::Text("Ця адмінка запущена без доступу до налаштувань каси.".into()),
        )
        .await;
    };
    let ctx = match load_ctx(&st, &s, &fiscal_number).await {
        Ok(c) => c,
        Err(why) => return unavailable_page(&st, &sess, &fiscal_number, why).await,
    };
    let mut flash = Flash::default();
    if let Some(number) = q.chek.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        match find_original(&st, &fiscal_number, number).await {
            Ok(Some(o)) => flash.original = Some(o),
            Ok(None) => {
                flash.message = Some((
                    format!("Продаж із номером «{number}» у цій касі не знайдено."),
                    Tone::Bad,
                ))
            }
            Err(e) => return internal_error("fiscal_documents", &e),
        }
    }
    render(&st, &sess, &fiscal_number, &ctx, flash).await
}

/// `POST /kasa/:fn/konsol/:op` — one console command (see the module docs).
pub(super) async fn post(
    State(st): State<AdminUiState>,
    Path((fiscal_number, op)): Path<(String, String)>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok((sess, s)) => (sess, s.clone()),
        Err(r) => return r,
    };
    if op == "pin-kasyra" {
        return pin_change(&st, &sess, &s, &fiscal_number, form).await;
    }
    let Some(op) = ConsoleOp::from_path(&op) else {
        return super::pages::not_found().await;
    };
    let ctx = match load_ctx(&st, &s, &fiscal_number).await {
        Ok(c) => c,
        Err(why) => return unavailable_page(&st, &sess, &fiscal_number, why).await,
    };
    let mut flash = Flash {
        posted: form.clone(),
        ..Flash::default()
    };
    // A return form is redrawn for its sale.
    if op == ConsoleOp::Return {
        if let Ok(Some(o)) = find_original(&st, &fiscal_number, field(&form, "chek")).await {
            flash.original = Some(o);
        }
    }
    let refuse = |mut flash: Flash, key: Option<String>, msg: String| {
        flash.message = Some((msg, Tone::Bad));
        flash.status = Some(StatusCode::BAD_REQUEST);
        if let Some(k) = key {
            flash.redraw = Some((op, k));
        }
        flash
    };

    // (1) The form's own key — minted when the form was drawn.
    let key = field(&form, "idem").to_string();
    if !is_console_key(&key) {
        let flash = refuse(flash, None, "Форма застаріла. Заповніть її ще раз.".into());
        return render(&st, &sess, &fiscal_number, &ctx, flash).await;
    }
    // (2) A cashier of this register.
    let cashier_id = field(&form, "cashier").to_string();
    if !ctx.cashiers.iter().any(|c| c.id == cashier_id) {
        let flash = refuse(flash, Some(key), "Оберіть касира цієї каси.".into());
        return render(&st, &sess, &fiscal_number, &ctx, flash).await;
    }
    // (3) What the form asks for — nothing is written while it is wrong.
    let (payload, reference) = match build_payload(&st, &fiscal_number, op, &form, &ctx).await {
        Ok(x) => x,
        Err(m) => {
            let flash = refuse(flash, Some(key), m);
            return render(&st, &sess, &fiscal_number, &ctx, flash).await;
        }
    };
    // (4) The chosen cashier's PIN.
    let entered = form.get("cashier_pin").cloned().unwrap_or_default();
    let outcome = {
        let _one_at_a_time = st.inner.pin_gate.lock().await;
        pin::check_entry(
            &st.inner.main,
            &st.inner.secure,
            UiRole::Cashier,
            &cashier_id,
            entered,
            now(&st),
            "console",
        )
        .await
    };
    match outcome {
        Ok(CheckOutcome::Ok) => {}
        Ok(CheckOutcome::Wrong { left }) => {
            let flash = refuse(
                flash,
                Some(key),
                format!("Невірний PIN касира. Залишилось спроб: {left}. Документ не видано."),
            );
            return render(&st, &sess, &fiscal_number, &ctx, flash).await;
        }
        Ok(CheckOutcome::Locked { until }) => {
            let flash = refuse(
                flash,
                Some(key),
                format!(
                    "Забагато невдалих спроб PIN цього касира. Спробуйте після {} (Київ). Документ не видано.",
                    super::html::kyiv(until)
                ),
            );
            return render(&st, &sess, &fiscal_number, &ctx, flash).await;
        }
        Err(e) => return internal_error("ui_credentials", &e),
    }

    // (5) THE ingress core, exactly as a request from the point-of-sale program.
    let cmd = CanonicalCommand {
        schema_version: SCHEMA_VERSION.to_string(),
        fiscal_number: fiscal_number.clone(),
        command_type: op.command_type(),
        idempotency_key: key.clone(),
        cashier_id: Some(cashier_id.clone()),
        department: None,
        return_check_number: reference,
        payload,
    };
    let seen_before = key_seen(&st, &fiscal_number, &key).await;
    let resp = handle_command(
        &cmd,
        &fiscal_number,
        ctx.driver_id.clone(),
        Protocol::Rest,
        &st.inner.main,
        &st.inner.secure,
        ctx.write_path.as_ref(),
    )
    .await;

    let (outcome_code, document_id) = match &resp.body {
        IngressBody::Success(r) => ("OK".to_string(), Some(r.document_id.clone())),
        IngressBody::XReport(_) => ("OK".to_string(), None),
        IngressBody::Error(e) => (e.error_code.clone(), e.document_id.clone()),
    };
    audit(
        &st,
        &fiscal_number,
        serde_json::json!({
            "command": op.path(),
            "cashier_id": cashier_id,
            "idempotency_key": key,
            "repeated_form": seen_before,
            "outcome": outcome_code,
            "http_status": resp.http_status,
            "document_id": document_id,
        }),
    )
    .await;

    let mut flash = Flash {
        posted: HashMap::from([("cashier".to_string(), cashier_id)]),
        ..Flash::default()
    };
    match resp.body {
        IngressBody::Success(r) => {
            flash.result = Some(
                result_html(
                    &st,
                    &fiscal_number,
                    op,
                    &r.document_id,
                    seen_before,
                    &settlement_html(op, &r),
                )
                .await,
            );
        }
        IngressBody::XReport(x) => {
            let link = print_link(
                &st,
                &fiscal_number,
                &format!("/kasa/{fiscal_number}/druk/x"),
            )
            .await;
            flash.result = Some(x_report_html(&x.turnover, x.cash_on_hand_kop, &link));
        }
        IngressBody::Error(e) => {
            flash.message = Some((refusal_message(op, &e), Tone::Bad));
            flash.status = Some(StatusCode::UNPROCESSABLE_ENTITY);
            // A refusal BEFORE the inbox (a conversion rule) keeps the form and its key:
            // nothing is recorded under it, so the corrected form is still the same request.
            if !key_seen(&st, &fiscal_number, &key).await {
                flash.posted = form.clone();
                flash.redraw = Some((op, key));
                if op == ConsoleOp::Return {
                    if let Ok(Some(o)) =
                        find_original(&st, &fiscal_number, field(&form, "chek")).await
                    {
                        flash.original = Some(o);
                    }
                }
            }
        }
    }
    render(&st, &sess, &fiscal_number, &ctx, flash).await
}

/// Is a request already recorded under this key (a repeated form)?
async fn key_seen(st: &AdminUiState, fiscal_number: &str, key: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
    )
    .bind(fiscal_number)
    .bind(key)
    .fetch_one(&st.inner.main)
    .await
    .map(|n| n > 0)
    .unwrap_or(false)
}

async fn audit(st: &AdminUiState, fiscal_number: &str, payload: serde_json::Value) {
    if let Err(e) = audit_log::append(
        &st.inner.main,
        "admin_ui",
        fiscal_number,
        AUDIT_EVENT,
        Severity::Info,
        Some(AUDIT_ACTOR),
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::error!(target: "prro::admin_ui", error = %e, "console audit row failed");
    }
}

/// How the receipt is settled, as the write path's answer states it: the cash rounding with the
/// sum to pay (on a return — the sum given back), and the change. Entries of the result's list
/// after `Сума`; nothing for what the answer does not carry.
fn settlement_html(op: ConsoleOp, r: &CanonicalResponse) -> String {
    let to_pay = if op == ConsoleOp::Return {
        "Повернуто покупцю"
    } else {
        "До сплати"
    };
    let kop = |k: u64| i64::try_from(k).unwrap_or(i64::MAX);
    [
        ("Заокруглення", "rounding", r.cash_rounding_kopecks),
        (to_pay, "to-pay", r.to_pay_kopecks.map(kop)),
        ("Решта", "change", r.change_kopecks.map(kop)),
    ]
    .into_iter()
    .filter_map(|(label, id, sum)| {
        let sum = esc(&money(sum?));
        Some(format!(
            "<dt>{label}</dt><dd class=\"num\" id=\"{id}\">{sum}</dd>"
        ))
    })
    .collect()
}

/// The issued document, as the ledger holds it, and how it is settled ([`settlement_html`]).
async fn result_html(
    st: &AdminUiState,
    fiscal_number: &str,
    op: ConsoleOp,
    document_hex: &str,
    repeated: bool,
    settlement: &str,
) -> String {
    let f = esc(fiscal_number);
    let doc = unhex16(document_hex);
    let view = match doc {
        Some(id) => register_views::document(&st.inner.main, fiscal_number, &id)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let mut s = String::from("<section class=\"card\" id=\"result\">");
    if repeated {
        s.push_str(&notice(
            "Цю форму вже було надіслано — новий документ не створено. Нижче — документ, виданий \
             за нею раніше.",
            Tone::Warn,
        ));
    }
    let Some(d) = view else {
        s.push_str(&format!(
            "<h2>{} — прийнято</h2>{}<p class=\"small\">Документ {} ще не видно в журналі каси.</p></section>",
            esc(op.title()),
            if settlement.is_empty() {
                String::new()
            } else {
                format!("<dl>{settlement}</dl>")
            },
            esc(document_hex)
        ));
        return s;
    };
    let kind = glossary::doc_type(&d.doc_type).unwrap_or(&d.doc_type);
    let (state_word, tone) = glossary::doc_state(&d.state, d.offline_origin, d.ruled_out)
        .unwrap_or(("невідомий стан", Tone::Warn));
    s.push_str(&format!("<h2>Видано: {} № {}</h2><dl>", esc(kind), d.lnd));
    match (&d.server_fiscal_no, d.offline_origin) {
        (Some(n), _) => s.push_str(&format!(
            "<dt>Фіскальний номер</dt><dd class=\"mono\" id=\"fiscal-no\">{}</dd>",
            esc(n)
        )),
        (None, true) => s.push_str(&format!(
            "<dt>Офлайн-код</dt><dd id=\"offline-code\">{}</dd>",
            super::pages::offline_code_html(d.offline_code.as_deref())
        )),
        (None, false) => {}
    }
    s.push_str(&format!(
        "<dt>Локальний номер</dt><dd id=\"local-no\">{}</dd><dt>Стан</dt><dd>{}</dd>",
        d.lnd,
        badge(state_word, tone)
    ));
    if let Some(t) = d.total_sum_kop {
        s.push_str(&format!(
            "<dt>Сума</dt><dd class=\"num\" id=\"total\">{}</dd>",
            esc(&money(t))
        ));
    }
    s.push_str(settlement);
    s.push_str(&format!(
        "</dl><p><a href=\"/kasa/{f}/chek/{}\">Документ у журналі каси →</a></p>{}</section>",
        esc(document_hex),
        print_link(
            st,
            fiscal_number,
            &format!("/kasa/{fiscal_number}/chek/{document_hex}/druk")
        )
        .await
    ));
    s
}

/// The result's link to the print page at `path` (opened beside the console); with the
/// register's `console_auto_print` on it carries `auto=1` — the page prints on load.
async fn print_link(st: &AdminUiState, fiscal_number: &str, path: &str) -> String {
    let auto = match print_settings::get(&st.inner.main, fiscal_number).await {
        Ok(s) => s.console_auto_print,
        Err(e) => {
            tracing::error!(target: "prro::admin_ui", error = %e, "print settings read");
            false
        }
    };
    format!(
        "<p><a href=\"{}{}\" target=\"_blank\" id=\"print-link\">Друк →</a></p>",
        esc(path),
        if auto { "?auto=1" } else { "" }
    )
}

fn unhex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// The X report: the shift's turnover so far (the Z aggregation, not a document) and the cash.
fn x_report_html(turnover: &serde_json::Value, cash_on_hand_kop: i64, print_link: &str) -> String {
    let t: ZTotals = serde_json::from_value(turnover.clone()).unwrap_or_default();
    let mut s = format!(
        "<section class=\"card\" id=\"result\"><h2>X-звіт</h2><dl>\
         <dt>Продажі</dt><dd class=\"num\" id=\"x-sales\">{}</dd>\
         <dt>Повернення</dt><dd class=\"num\" id=\"x-returns\">{}</dd>\
         <dt>Чеків продажу / повернення</dt><dd>{} / {}</dd>\
         <dt>Готівка в касі</dt><dd class=\"num\" id=\"x-cash\">{}</dd></dl>",
        esc(&money(t.sales())),
        esc(&money(t.returns())),
        t.sell_count,
        t.return_count,
        esc(&money(cash_on_hand_kop)),
    );
    if !t.payments.is_empty() {
        s.push_str("<div class=\"table-wrap\"><table><thead><tr><th>Форма оплати</th><th>Отримано</th><th>Видано</th></tr></thead><tbody>");
        for p in &t.payments {
            s.push_str(&format!(
                "<tr><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
                esc(&p.name),
                esc(&money(p.sum_in_kop)),
                esc(&money(p.sum_out_kop))
            ));
        }
        s.push_str("</tbody></table></div>");
    }
    for p in &t.payments {
        if let Some(line) = rounding_line(&p.name, [p.smim, p.smip, p.smom, p.smop]) {
            s.push_str(&line);
        }
    }
    for sv in &t.service_sums {
        s.push_str(&format!(
            "<p class=\"small\">{}: внесено {}, видано {}</p>",
            esc(&sv.name),
            esc(&money(sv.sum_in_kop)),
            esc(&money(sv.sum_out_kop))
        ));
    }
    s.push_str("<p class=\"small\">X-звіт не є фіскальним документом: нічого не записано і не надіслано.</p>");
    s.push_str(print_link);
    s.push_str("</section>");
    s
}

/// The refusal shown to the cashier: the table's line — except a cashier's shift open on
/// another register whose number the tax service named (carried as its own field), and a document
/// that waits for a person (`document_id`): the answer's own text names it and says what to do.
fn refusal_message(op: ConsoleOp, e: &CanonicalErrorResponse) -> String {
    if e.document_id.is_some()
        && matches!(
            e.error_code.as_str(),
            "AWAITS_OPERATOR_RULING" | "Z_QUIESCENCE_PENDING"
        )
    {
        return e.error_message.clone();
    }
    match (e.error_code.as_str(), e.other_fiscal_number.as_deref()) {
        ("CASHIER_SHIFT_OPEN_ELSEWHERE", Some(other)) => {
            format!("Зміну не відкрито: у касира вже відкрита зміна на касі {other}")
        }
        _ => refusal_text(op, &e.error_code),
    }
}

/// A refusal of the write path in plain Ukrainian (the code itself shown alongside).
fn refusal_text(op: ConsoleOp, code: &str) -> String {
    // A document in another cashier's shift (operator decision 2026-12-13: E9, E39).
    match (op, code) {
        (ConsoleOp::Sale, "SIGNER_CASHIER_MISMATCH") => {
            return format!(
                "Продаж не проведено: у зміні підписує лише касир, що її відкрив (код {code})."
            );
        }
        (ConsoleOp::Return, "SIGNER_CASHIER_MISMATCH") => {
            return format!(
                "Повернення не проведено: у зміні підписує лише касир, що її відкрив (код {code})."
            );
        }
        (ConsoleOp::ServiceIn, "SIGNER_CASHIER_MISMATCH") => {
            return format!(
                "Внесення не проведено: у зміні підписує лише касир, що її відкрив (код {code})."
            );
        }
        (ConsoleOp::ServiceOut, "SIGNER_CASHIER_MISMATCH") => {
            return format!(
                "Видачу не проведено: у зміні підписує лише касир, що її відкрив (код {code})."
            );
        }
        _ => {}
    }
    let why = match code {
        "NO_OPEN_SHIFT" => "зміну не відкрито",
        "SHIFT_ALREADY_OPEN" => "зміну вже відкрито",
        "SHIFT_CLOSE_BY_OTHER_CASHIER" => {
            "закрити зміну може касир, який її відкрив, або старший касир"
        }
        "SIGNER_CASHIER_MISMATCH" => "документ у зміні видає касир, який її відкрив",
        "SHIFT_RELEASE_NEEDS_SENIOR_CASHIER" => "цю зміну може закрити лише старший касир",
        "CASHIER_NOT_REGISTERED" => "касир не зареєстрований на цій касі",
        "CASHIER_KEY_UNAVAILABLE" => {
            "ключ касира не завантажено — перевірте ключ і перезапустіть службу"
        }
        "CASHIER_KEY_CHANGING" => {
            "шлюз саме переходить на новий ключ касира — повторіть відкриття зміни за кілька секунд"
        }
        "OPERATOR_KEY_EXPIRING" => "ключ касира скоро закінчується — зміну не відкрито",
        "SHIFT_OPENER_KEY_UNAVAILABLE" => {
            "ключ касира, що відкрив зміну, не завантажено — офлайн-сесію не відкрито"
        }
        "CASH_INSUFFICIENT" | "CASH_INSUFFICIENT_IN_LEASE" => "у касі недостатньо готівки",
        "CASH_CAP_EXCEEDED" => "готівкою можна прийняти не більше 49 999,99 грн за чек",
        "UNDERPAYMENT_REFUSED" => "оплачено менше, ніж коштує чек",
        "CHANGE_EXCEEDS_CASH" => "решта більша, ніж оплачено готівкою (решту дають лише з готівки)",
        "RETURN_PAYMENTS_MISMATCH" => "при поверненні виплачують рівно суму повернення",
        "DECLARED_TOTAL_MISMATCH" => "сума чека не дорівнює сумі товарів",
        "CASH_ROUNDING_TOO_LARGE" => "заокруглення готівки більше ніж 50 копійок",
        "CASH_ROUNDING_WITHOUT_CASH" => "заокруглення можливе лише при оплаті готівкою",
        "CASH_ROUNDING_WITH_NON_CASH" => {
            "заокруглення при оплаті і готівкою, і карткою не підтримується"
        }
        "CASH_ROUNDING_TOTAL_NOT_POSITIVE" => "після заокруглення сума до сплати не більша за нуль",
        "CASH_ROUNDING_NOT_TEN_KOPECKS" => {
            "після заокруглення сума до сплати не кратна 10 копійкам"
        }
        "CASH_ROUNDING_NOT_SUPPORTED" => "заокруглення буває лише у чеку продажу чи повернення",
        "ARTICLE_CODE_INVALID" => {
            "код товару порожній, довший за 64 знаки або має недозволені символи"
        }
        "DOCUMENT_TEXT_INVALID" => {
            "у назві товару, штрихкоді, коді УКТ ЗЕД, реквізиті термінала чи назві форми оплати \
             є символ, якого не може бути в чеку"
        }
        "TAX_GROUP_NOT_ALLOWED" => "ця податкова група на касі заборонена",
        "EXCISE_SALE_NOT_ALLOWED" => "на касі не дозволено продаж підакцизних товарів",
        "EXCISE_UKTZED_REQUIRED" => "для підакцизної групи потрібен код УКТ ЗЕД",
        "EXCISE_STAMP_INVALID" => "акцизна марка — 4 латинські літери та 6 цифр",
        "EXCISE_STAMP_REPEATED" => "акцизна марка повторюється",
        "EXCISE_STAMP_COUNT_MISMATCH" => {
            "каса продає поштучно: ціла кількість і одна акцизна марка на кожну пляшку"
        }
        "ZERO_PRICE_LINE" => "рядок із нульовою сумою",
        "IDEMPOTENCY_CONFLICT" => "цю форму вже надіслано з іншими даними — оновіть сторінку",
        "IN_PROGRESS" => "документ ще обробляється — перевірте журнал каси за хвилину",
        "Z_QUIESCENCE_PENDING" => {
            "у зміні є документ, який ще не підтверджено, — повторіть за хвилину"
        }
        "DPS_UNREACHABLE" => "податкова не відповідає, а перейти в офлайн каса зараз не може",
        "OFFLINE_CODE_RESERVE_HELD" => "закінчуються офлайн-коди — їх залишено для закриття зміни",
        "OFFLINE_CODES_TOO_FEW_FOR_SHIFT" => {
            "замало офлайн-кодів, щоб відкрити зміну і потім закрити її Z-звітом"
        }
        "OFFLINE_CODES_TOO_FEW_TO_CLOSE" => {
            "замало офлайн-кодів, щоб закрити зміну без зв'язку — повторіть, коли зв'язок повернеться"
        }
        "NODE_STOP_MODE" => "касу зупинено — див. сторінку «Обслуговування»",
        "NODE_WAITS_TAX_SERVICE" => {
            "каса чекає відповіді податкової про попередній документ і запрацює сама — повторіть \
             за хвилину"
        }
        "NODE_BLOCKED" => "касу заблоковано",
        "REGISTER_DEREGISTERED" => {
            "касу знято з обліку в податковій; працюйте на новій зареєстрованій касі"
        }
        "NODE_GOING_ONLINE" => "каса повертається онлайн — повторіть за хвилину",
        "FISCAL_REJECTED" => "податкова відхилила документ",
        "CASHIER_SHIFT_OPEN_ELSEWHERE" => "у касира вже відкрита зміна на іншій касі",
        "SHIFT_DURATION_LIMIT_EXCEEDED" => "зміна триває понад 24 години — закрийте її Z-звітом",
        _ => "",
    };
    if why.is_empty() {
        format!("{}: документ не видано (код {code}).", op.title())
    } else {
        format!("{}: документ не видано — {why} (код {code}).", op.title())
    }
}

/// `POST /kasa/:fn/konsol/pin-kasyra` — a cashier changes their own PIN (the current one, or
/// the factory 2101, first).
async fn pin_change(
    st: &AdminUiState,
    sess: &Session,
    s: &AdminSettings,
    fiscal_number: &str,
    form: HashMap<String, String>,
) -> Response {
    let ctx = match load_ctx(st, s, fiscal_number).await {
        Ok(c) => c,
        Err(why) => return unavailable_page(st, sess, fiscal_number, why).await,
    };
    let cashier_id = field(&form, "cashier").to_string();
    let mut flash = Flash {
        posted: HashMap::from([("cashier".to_string(), cashier_id.clone())]),
        status: Some(StatusCode::BAD_REQUEST),
        ..Flash::default()
    };
    let current = form.get("current").cloned().unwrap_or_default();
    let new = form.get("new").cloned().unwrap_or_default();
    let confirm = form.get("confirm").cloned().unwrap_or_default();
    let refusal = if !ctx.cashiers.iter().any(|c| c.id == cashier_id) {
        Some("Оберіть касира цієї каси.")
    } else if !pin::is_valid_pin_format(&new) {
        Some("Новий PIN має складатися з 4–12 цифр.")
    } else if new != confirm {
        Some("Новий PIN і повтор не збігаються.")
    } else if new == DEFAULT_PIN {
        Some("Заводський PIN 2101 використати не можна — оберіть інший.")
    } else {
        None
    };
    if let Some(m) = refusal {
        flash.message = Some((m.to_string(), Tone::Bad));
        return render(st, sess, fiscal_number, &ctx, flash).await;
    }
    let _one_at_a_time = st.inner.pin_gate.lock().await;
    let checked = pin::check_entry(
        &st.inner.main,
        &st.inner.secure,
        UiRole::Cashier,
        &cashier_id,
        current,
        now(st),
        "pin_change",
    )
    .await;
    let message = match checked {
        Ok(CheckOutcome::Ok) => {
            if let Err(e) = pin::change(
                &st.inner.main,
                &st.inner.secure,
                UiRole::Cashier,
                &cashier_id,
                new,
                st.inner.kdf_iterations,
                now(st),
            )
            .await
            {
                return internal_error("ui_credentials", &e);
            }
            flash.status = None;
            ("PIN касира змінено.".to_string(), Tone::Ok)
        }
        Ok(CheckOutcome::Wrong { left }) => (
            format!("Поточний PIN невірний. Залишилось спроб: {left}."),
            Tone::Bad,
        ),
        Ok(CheckOutcome::Locked { until }) => (
            format!(
                "Забагато невдалих спроб. Спробуйте після {} (Київ).",
                super::html::kyiv(until)
            ),
            Tone::Bad,
        ),
        Err(e) => return internal_error("ui_credentials", &e),
    };
    flash.message = Some(message);
    drop(_one_at_a_time);
    // Re-read: the default-PIN warning must reflect the change.
    let ctx = match load_ctx(st, s, fiscal_number).await {
        Ok(c) => c,
        Err(why) => return unavailable_page(st, sess, fiscal_number, why).await,
    };
    render(st, sess, fiscal_number, &ctx, flash).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The X report and the service cash operations are outline buttons; opening and closing
    /// the shift, a sale and a return are filled (no class).
    #[test]
    fn side_operations_have_outline_buttons() {
        for op in ConsoleOp::ALL {
            let want = match op {
                ConsoleOp::XReport | ConsoleOp::ServiceIn | ConsoleOp::ServiceOut => {
                    " class=\"secondary\""
                }
                _ => "",
            };
            assert_eq!(button_class(op), want, "{op:?}");
        }
    }

    /// The folded parts open only for a reason: the return for a found sale, the service cash
    /// for a refused service form (not for another refused form), the PIN for a cashier on the
    /// factory PIN.
    #[test]
    fn folded_parts_open_only_for_their_reason() {
        assert_eq!(open_parts(false, None, false), [false, false, false]);
        assert_eq!(open_parts(true, None, false), [true, false, false]);
        for op in [ConsoleOp::ServiceIn, ConsoleOp::ServiceOut] {
            assert_eq!(open_parts(false, Some(op), false), [false, true, false]);
        }
        for op in [
            ConsoleOp::OpenShift,
            ConsoleOp::Sale,
            ConsoleOp::Return,
            ConsoleOp::XReport,
            ConsoleOp::ZReport,
        ] {
            assert_eq!(open_parts(false, Some(op), false), [false, false, false]);
        }
        assert_eq!(open_parts(false, None, true), [false, false, true]);
        assert_eq!(open_attr(true), " open");
        assert_eq!(open_attr(false), "");
    }

    /// The shift's form: one cashier + PIN, a disabled hidden first button (Enter sends
    /// nothing), then a button per operation posting to that operation with ITS key — no key
    /// field of the form's own, so only the pressed button's key is sent.
    #[test]
    fn the_shift_form_has_one_cashier_and_a_key_per_button() {
        let s = shift_form(
            "4000000001",
            "tok",
            "<WHO>",
            [
                (ConsoleOp::OpenShift, "console-a".into(), "Відкрити"),
                (ConsoleOp::XReport, "console-b".into(), "X"),
                (ConsoleOp::ZReport, "console-c".into(), "Z"),
            ],
        );
        assert!(
            s.starts_with(
                "<form method=\"post\" action=\"/kasa/4000000001/konsol/vidkryty-zminu\" \
                 class=\"row-form\"><input type=\"hidden\" name=\"csrf\" value=\"tok\">\
                 <button type=\"submit\" disabled hidden tabindex=\"-1\" aria-hidden=\"true\">\
                 </button><WHO><div class=\"break\"></div><div><button type=\"submit\" \
                 formaction=\"/kasa/4000000001/konsol/vidkryty-zminu\""
            ),
            "{s}"
        );
        assert_eq!(s.matches("<WHO>").count(), 1, "one cashier + PIN: {s}");
        assert_eq!(s.matches("name=\"idem\"").count(), 3, "{s}");
        assert!(!s.contains("type=\"hidden\" name=\"idem\""), "{s}");
        for (op, key, class) in [
            ("vidkryty-zminu", "console-a", ""),
            ("x-zvit", "console-b", " class=\"secondary\""),
            ("z-zvit", "console-c", ""),
        ] {
            assert!(
                s.contains(&format!(
                    "<button{class} type=\"submit\" formaction=\"/kasa/4000000001/konsol/{op}\" \
                     name=\"idem\" value=\"{key}\">"
                )),
                "{op}: {s}"
            );
        }
        assert!(s.ends_with("Z</button></div></form>"), "{s}");
    }

    #[test]
    fn fixed_point_parsing_never_uses_floats() {
        assert_eq!(parse_fixed("12,50", 2), Some(1250));
        assert_eq!(parse_fixed("12.5", 2), Some(1250));
        assert_eq!(parse_fixed("3", 2), Some(300));
        assert_eq!(parse_fixed(" 1 000,01 ", 2), Some(100_001));
        assert_eq!(parse_fixed("0,357", 3), Some(357));
        assert_eq!(parse_fixed(",5", 3), Some(500));
        assert_eq!(parse_fixed("1,234", 2), None);
        assert_eq!(parse_fixed("-1", 2), None);
        assert_eq!(parse_fixed("", 2), None);
        assert_eq!(parse_fixed("1e3", 2), None);
        assert_eq!(parse_fixed(".", 2), None);
    }

    #[test]
    fn line_sum_is_the_converters_half_up() {
        // 0.357 kg × 45.90 = 16.3863 → 16.39
        assert_eq!(line_sum_kop(4590, 357), Some(1639));
        assert_eq!(line_sum_kop(1250, 2000), Some(2500));
        assert_eq!(line_sum_kop(1, 500), Some(1));
        assert_eq!(line_sum_kop(1, 499), Some(0));
    }

    #[test]
    fn console_keys() {
        let k = new_idempotency_key();
        assert!(is_console_key(&k), "{k}");
        assert_ne!(k, new_idempotency_key());
        assert!(!is_console_key("console-XYZ"));
        assert!(!is_console_key("idem-from-1c"));
        assert!(!is_console_key(&format!("{}A", &k[..k.len() - 1])));
    }

    #[test]
    fn a_derived_code_is_stable_and_a_recent_one_wins() {
        let a = code_for("Хліб", None, &[]);
        assert_eq!(a, code_for(" хліб ", None, &[]));
        assert!(
            matches!(a, ArticleCode::Number(n) if (9_000_000..10_000_000).contains(&n)),
            "{a:?}"
        );
        let mut recent = vec![RecentGood {
            name: "Хліб".into(),
            code: "42".into(),
            price_kop: 0,
            group: None,
            uktzed: None,
            barcode: None,
        }];
        assert_eq!(code_for("Хліб", None, &recent), 42.into());
        assert_eq!(code_for("Хліб", Some(7), &recent), 7.into());
        // A text code goes on as it was sold; "007" is not the number 7.
        for text in ["А-12", "007"] {
            recent[0].code = text.into();
            assert_eq!(
                code_for("Хліб", None, &recent),
                ArticleCode::Text(text.into())
            );
        }
    }

    /// The derived code goes into the fiscal document as the good's code: the same name must
    /// get the same code in every release (pinned values, not the formula again).
    #[test]
    fn a_derived_code_is_pinned_across_releases() {
        assert_eq!(code_for("Хліб", None, &[]), 9_247_302.into());
        assert_eq!(code_for("Горілка", None, &[]), 9_049_746.into());
        assert_eq!(code_for("Молоко", None, &[]), 9_932_097.into());
    }

    /// Only digits (and one decimal separator): a sign is not a digit, before or after it.
    #[test]
    fn a_sign_is_not_a_digit() {
        assert_eq!(parse_fixed("+1", 2), None);
        assert_eq!(parse_fixed("1.+5", 2), None);
        assert_eq!(parse_fixed("1,+5", 3), None);
    }

    /// Split as typed; each stamp judged by the ingress's ONE shape rule (4 Latin capitals and 6
    /// digits — operator ruling 2026-12-16), nothing corrected.
    #[test]
    fn excise_stamps_split_on_spaces_commas_semicolons_and_lines() {
        assert_eq!(
            parse_stamps("ABCD000001;ABCD000002, ABCD000003\nABCD000004\tABCD000005").unwrap(),
            vec![
                "ABCD000001",
                "ABCD000002",
                "ABCD000003",
                "ABCD000004",
                "ABCD000005"
            ]
        );
        for bad in [
            "abcd000001",
            "ABCD00000",
            "ABCD0000011",
            "АBCD000001",
            "AB\u{1}D000001",
        ] {
            assert_eq!(
                parse_stamps(&format!("ABCD000001 {bad}")).unwrap_err(),
                "Акцизна марка — 4 латинські літери та 6 цифр, наприклад ABCD123456.",
                "{bad:?}"
            );
        }
    }

    const TAX: &[i64] = &[1, 2, 3];

    /// The SECOND row of the sale form (index 1 — "Рядок 2" to the cashier).
    fn row2(pairs: &[(&str, &str)]) -> Result<Option<FiscalLine>, String> {
        let form: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (format!("{k}_1"), v.to_string()))
            .collect();
        parse_sale_line(&form, 1, TAX, &[])
    }

    fn ok_row(pairs: &[(&str, &str)]) -> FiscalLine {
        row2(pairs)
            .unwrap_or_else(|e| panic!("{pairs:?}: {e}"))
            .expect("a line")
    }

    #[test]
    fn a_sale_line_is_refused_with_the_row_number_the_cashier_sees() {
        assert_eq!(
            row2(&[("price", "10"), ("group", "1")]).unwrap_err(),
            "Рядок 2: назва товару — від 1 до 128 знаків.",
            "a priced line without a name"
        );
        assert_eq!(
            row2(&[("name", "Хліб"), ("price", "0"), ("group", "1")]).unwrap_err(),
            "Рядок 2: ціна — сума в гривнях, наприклад 12,50."
        );
        assert_eq!(
            row2(&[
                ("name", "Хліб"),
                ("price", "1"),
                ("qty", "0"),
                ("group", "1")
            ])
            .unwrap_err(),
            "Рядок 2: кількість — число, до трьох знаків після коми."
        );
        assert_eq!(
            row2(&[("name", "Хліб"), ("price", "1"), ("group", "9")]).unwrap_err(),
            "Рядок 2: оберіть податкову групу.",
            "a group the register does not offer"
        );
        assert_eq!(
            row2(&[("qty", "3"), ("group", "1")]).unwrap(),
            None,
            "empty row"
        );
    }

    #[test]
    fn a_name_is_one_to_128_characters() {
        let at_limit = "Я".repeat(128);
        assert_eq!(
            ok_row(&[("name", &at_limit), ("price", "1"), ("group", "1")]).name,
            at_limit
        );
        assert!(row2(&[("name", &"Я".repeat(129)), ("price", "1"), ("group", "1")]).is_err());
    }

    #[test]
    fn uktzed_is_four_to_ten_digits() {
        let base = [("name", "Хліб"), ("price", "1"), ("group", "1")];
        for good in ["1234", "2208208400", "22 08 20"] {
            let mut f = base.to_vec();
            f.push(("uktzed", good));
            assert!(ok_row(&f).uktzed.is_some(), "{good}");
        }
        for bad in ["123", "22082084001", "12AB", "12345678AB"] {
            let mut f = base.to_vec();
            f.push(("uktzed", bad));
            assert_eq!(
                row2(&f).unwrap_err(),
                "Рядок 2: код УКТЗЕД — від 4 до 10 цифр.",
                "{bad}"
            );
        }
    }

    /// One excise stamp per unit is the rule of a register that sells by whole bottles only (a
    /// shop selling by the piece; operator rulings 2026-12-16) — the ingress's ONE rule
    /// (`convert::excise_stamp_refusal`), applied to the line this form builds; the form itself no
    /// longer counts stamps, so a sale by the portion is possible from the console too.
    #[test]
    fn one_excise_stamp_per_unit() {
        use crate::runtime::ingress::convert::{excise_stamp_refusal, ConvertError};
        let base = [("name", "Горілка"), ("price", "199,99"), ("group", "1")];
        let with = |qty: &str, stamps: &str| {
            let mut f = base.to_vec();
            f.push(("qty", qty));
            f.push(("stamps", stamps));
            row2(&f).unwrap().expect("the form builds the line")
        };
        let strict = |line: FiscalLine| excise_stamp_refusal(&[line], true);
        let by_portion = |line: FiscalLine| excise_stamp_refusal(&[line], false);

        let two = with("2", "ABCD000001;ABCD000002");
        assert_eq!(two.excise_stamps, vec!["ABCD000001", "ABCD000002"]);
        assert!(strict(two.clone()).is_none());
        assert!(by_portion(two).is_none());
        for (qty, stamps) in [
            ("2", "ABCD000001"),
            ("1,5", "ABCD000001 ABCD000002"),
            ("1", "ABCD000001 ABCD000002"),
            ("0,05", "ABCD000001"),
        ] {
            assert!(
                matches!(
                    strict(with(qty, stamps)),
                    Some(ConvertError::ExciseStampCountMismatch { .. })
                ),
                "by whole bottles only: {qty} with {stamps}"
            );
            assert!(
                by_portion(with(qty, stamps)).is_none(),
                "by the portion: {qty} with {stamps}"
            );
        }
    }

    /// The cashier's shift open on another register: with that register's number (its own
    /// field of the answer) the cashier reads which register; without it, the table's line.
    /// Any other refusal keeps the table's line even if a number were present.
    #[test]
    fn shift_open_elsewhere_names_the_other_register() {
        let refusal = |code: &str, other: Option<&str>| CanonicalErrorResponse {
            ok: false,
            request_id: "r".to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            error_code: code.to_string(),
            error_message: "tax service code -2: …".to_string(),
            config_drift: false,
            other_fiscal_number: other.map(str::to_string),
            document_id: None,
            server_fiscal_no: None,
        };
        assert_eq!(
            refusal_message(
                ConsoleOp::OpenShift,
                &refusal("CASHIER_SHIFT_OPEN_ELSEWHERE", Some("4000000099"))
            ),
            "Зміну не відкрито: у касира вже відкрита зміна на касі 4000000099"
        );
        assert_eq!(
            refusal_message(
                ConsoleOp::OpenShift,
                &refusal("CASHIER_SHIFT_OPEN_ELSEWHERE", None)
            ),
            refusal_text(ConsoleOp::OpenShift, "CASHIER_SHIFT_OPEN_ELSEWHERE")
        );
        assert!(
            refusal_text(ConsoleOp::OpenShift, "CASHIER_SHIFT_OPEN_ELSEWHERE")
                .contains("у касира вже відкрита зміна на іншій касі")
        );
        assert_eq!(
            refusal_message(
                ConsoleOp::OpenShift,
                &refusal("FISCAL_REJECTED", Some("4000000099"))
            ),
            refusal_text(ConsoleOp::OpenShift, "FISCAL_REJECTED")
        );
    }

    /// A document that waits for a person: the cashier reads the answer's own text (it names the
    /// document and the action), never "not issued". A Z report that waits for documents settling
    /// by themselves carries no document and keeps the table's line.
    #[test]
    fn a_document_waiting_for_a_person_is_told_in_the_answers_own_words() {
        let answer = |code: &str, text: &str, document_id: Option<&str>| CanonicalErrorResponse {
            ok: false,
            request_id: "r".to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            error_code: code.to_string(),
            error_message: text.to_string(),
            config_drift: false,
            other_fiscal_number: None,
            document_id: document_id.map(str::to_string),
            server_fiscal_no: None,
        };
        for (op, code) in [
            (ConsoleOp::Sale, "AWAITS_OPERATOR_RULING"),
            (ConsoleOp::ZReport, "Z_QUIESCENCE_PENDING"),
        ] {
            assert_eq!(
                refusal_message(op, &answer(code, "Документ очікує", Some("ab"))),
                "Документ очікує",
                "{code}"
            );
        }
        assert_eq!(
            refusal_message(
                ConsoleOp::ZReport,
                &answer("Z_QUIESCENCE_PENDING", "node refused", None)
            ),
            refusal_text(ConsoleOp::ZReport, "Z_QUIESCENCE_PENDING")
        );
    }

    /// Every refusal code of the write path reaches the cashier with its reason in words —
    /// and the reasons are not interchangeable. An unknown code still names the code.
    #[test]
    fn every_write_path_refusal_is_explained() {
        const CODES: &[&str] = &[
            "NO_OPEN_SHIFT",
            "SHIFT_ALREADY_OPEN",
            "SHIFT_CLOSE_BY_OTHER_CASHIER",
            "SIGNER_CASHIER_MISMATCH",
            "SHIFT_RELEASE_NEEDS_SENIOR_CASHIER",
            "CASHIER_NOT_REGISTERED",
            "CASHIER_KEY_UNAVAILABLE",
            "CASHIER_KEY_CHANGING",
            "OPERATOR_KEY_EXPIRING",
            "SHIFT_OPENER_KEY_UNAVAILABLE",
            "CASH_INSUFFICIENT",
            "CASH_INSUFFICIENT_IN_LEASE",
            "CASH_CAP_EXCEEDED",
            "UNDERPAYMENT_REFUSED",
            "CHANGE_EXCEEDS_CASH",
            "RETURN_PAYMENTS_MISMATCH",
            "DECLARED_TOTAL_MISMATCH",
            "CASH_ROUNDING_TOO_LARGE",
            "CASH_ROUNDING_WITHOUT_CASH",
            "CASH_ROUNDING_WITH_NON_CASH",
            "CASH_ROUNDING_TOTAL_NOT_POSITIVE",
            "CASH_ROUNDING_NOT_TEN_KOPECKS",
            "CASH_ROUNDING_NOT_SUPPORTED",
            "ARTICLE_CODE_INVALID",
            "DOCUMENT_TEXT_INVALID",
            "TAX_GROUP_NOT_ALLOWED",
            "EXCISE_SALE_NOT_ALLOWED",
            "EXCISE_UKTZED_REQUIRED",
            "EXCISE_STAMP_INVALID",
            "EXCISE_STAMP_REPEATED",
            "EXCISE_STAMP_COUNT_MISMATCH",
            "ZERO_PRICE_LINE",
            "IDEMPOTENCY_CONFLICT",
            "IN_PROGRESS",
            "Z_QUIESCENCE_PENDING",
            "DPS_UNREACHABLE",
            "OFFLINE_CODE_RESERVE_HELD",
            "OFFLINE_CODES_TOO_FEW_FOR_SHIFT",
            "OFFLINE_CODES_TOO_FEW_TO_CLOSE",
            "NODE_STOP_MODE",
            "NODE_WAITS_TAX_SERVICE",
            "NODE_BLOCKED",
            "REGISTER_DEREGISTERED",
            "NODE_GOING_ONLINE",
            "FISCAL_REJECTED",
            "SHIFT_DURATION_LIMIT_EXCEEDED",
            "CASHIER_SHIFT_OPEN_ELSEWHERE",
        ];
        let mut reasons = std::collections::HashSet::new();
        // Through an op none of whose refusals has words of its own (a sale's signer mismatch
        // has, since 2026-12-13 — `service_cash_by_another_cashier_is_told_in_its_own_words`).
        for code in CODES {
            let text = refusal_text(ConsoleOp::OpenShift, code);
            let reason = text
                .strip_prefix("Відкрити зміну: документ не видано — ")
                .and_then(|r| r.strip_suffix(&format!(" (код {code}).")))
                .unwrap_or_else(|| panic!("{code}: no reason in {text:?}"));
            assert!(!reason.is_empty(), "{code}");
            reasons.insert(reason.to_string());
        }
        // The two cash-shortage codes share one reason.
        assert_eq!(reasons.len(), CODES.len() - 1);
        assert_eq!(
            refusal_text(ConsoleOp::ZReport, "SOMETHING_NEW"),
            "Z-звіт (закрити зміну): документ не видано (код SOMETHING_NEW)."
        );
    }

    /// A sale, a return and service cash refused because another cashier opened the shift
    /// (operator decision 2026-12-13: E9, E39) say so in their own words; any other op keeps
    /// the general reason, which no longer names a senior cashier.
    #[test]
    fn service_cash_by_another_cashier_is_told_in_its_own_words() {
        assert_eq!(
            refusal_text(ConsoleOp::Sale, "SIGNER_CASHIER_MISMATCH"),
            "Продаж не проведено: у зміні підписує лише касир, що її відкрив \
             (код SIGNER_CASHIER_MISMATCH)."
        );
        assert_eq!(
            refusal_text(ConsoleOp::Return, "SIGNER_CASHIER_MISMATCH"),
            "Повернення не проведено: у зміні підписує лише касир, що її відкрив \
             (код SIGNER_CASHIER_MISMATCH)."
        );
        assert_eq!(
            refusal_text(ConsoleOp::ServiceIn, "SIGNER_CASHIER_MISMATCH"),
            "Внесення не проведено: у зміні підписує лише касир, що її відкрив \
             (код SIGNER_CASHIER_MISMATCH)."
        );
        assert_eq!(
            refusal_text(ConsoleOp::ServiceOut, "SIGNER_CASHIER_MISMATCH"),
            "Видачу не проведено: у зміні підписує лише касир, що її відкрив \
             (код SIGNER_CASHIER_MISMATCH)."
        );
        assert_eq!(
            refusal_text(ConsoleOp::XReport, "SIGNER_CASHIER_MISMATCH"),
            "X-звіт: документ не видано — документ у зміні видає касир, який її відкрив \
             (код SIGNER_CASHIER_MISMATCH)."
        );
        // Other refusals of these ops keep the table's words.
        assert_eq!(
            refusal_text(ConsoleOp::ServiceOut, "CASH_INSUFFICIENT"),
            "Службова видача: документ не видано — у касі недостатньо готівки \
             (код CASH_INSUFFICIENT)."
        );
    }
}
