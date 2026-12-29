//! Read-only ledger pages: a register's shifts, one shift's documents, one receipt, the
//! period report — and the backup status block of the overview.
//!
//! No total is computed here: a shift's totals are the Z aggregation of that shift
//! (`convert::aggregate_z_payload_for_shift`, over `counted_in_turnover` receipts), its cash
//! is `cash_ledger`'s, a receipt's taxes are the Z tax derivation applied to that receipt
//! (`convert::receipt_tax_summaries_json`), and the period report is `prro period-report`'s
//! own function (`services::period_report::period_report`). Every value is escaped.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;

use super::glossary::{self, Tone};
use super::html::{self, esc, kyiv, kyiv_str, money, RegisterTab};
use super::pages::{
    active_names, badge, cashier_names, format_qty, internal_error, now, offline_code_html,
    payload_summary, session, signed_in_page, to_login,
};
use super::{paging, AdminUiState};
use crate::db::models::enums::DocType;
use crate::db::models::ids::ShiftId;
use crate::db::repositories::fiscal_number_config;
use crate::db::repositories::register_views::{self, DocumentView, ShiftSummary};
use crate::runtime::ingress::convert::{cash_rounding_of, CashRounding};
use crate::services::print_view::{self, Selector};

/// Shifts per page.
pub const SHIFTS_PAGE_SIZE: u32 = 20;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
    }
    Some(out)
}

pub(super) fn not_found(csrf: &str, what: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Html(html::page(
            "Не знайдено",
            Some(csrf),
            None,
            &format!(
                "<div class=\"card\"><h1>Не знайдено</h1><p>{}</p><p><a href=\"/\">До списку кас</a></p></div>",
                esc(what)
            ),
        )),
    )
        .into_response()
}

pub(super) fn bad_request(csrf: &str, what: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Html(html::page(
            "Помилка запиту",
            Some(csrf),
            None,
            &format!(
                "<div class=\"card\"><h1>Помилка запиту</h1><p>{}</p></div>",
                esc(what)
            ),
        )),
    )
        .into_response()
}

/// The register must exist; `Err` is the response to return.
pub(super) async fn known_register(
    st: &AdminUiState,
    csrf: &str,
    fiscal_number: &str,
) -> Result<(), Response> {
    match fiscal_number_config::get(&st.inner.main, fiscal_number).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(not_found(
            csrf,
            &format!("Каси {fiscal_number} у шлюзі немає."),
        )),
        Err(e) => Err(internal_error("fiscal_number_config", &e)),
    }
}

// ───────────────────────────── shift totals ─────────────────────────────

/// What the shift pages show of the shift's Z aggregation (`ZReportOut`).
#[derive(Debug, Default, Deserialize)]
pub(super) struct ZTotals {
    #[serde(default)]
    pub(super) payments: Vec<ZPayment>,
    #[serde(default)]
    pub(super) service_sums: Vec<ZService>,
    #[serde(default)]
    pub(super) sell_count: u64,
    #[serde(default)]
    pub(super) return_count: u64,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ZPayment {
    pub(super) name: String,
    pub(super) sum_in_kop: i64,
    pub(super) sum_out_kop: i64,
    /// Cash rounding: sales down / up, returns down / up; absent = none.
    #[serde(default)]
    pub(super) smim: i64,
    #[serde(default)]
    pub(super) smip: i64,
    #[serde(default)]
    pub(super) smom: i64,
    #[serde(default)]
    pub(super) smop: i64,
}

/// A form's cash rounding over a report, `sales down / sales up / returns down / returns up`:
/// one line, `None` when nothing was rounded.
pub(super) fn rounding_line(form: &str, [smim, smip, smom, smop]: [i64; 4]) -> Option<String> {
    ([smim, smip, smom, smop] != [0; 4]).then(|| {
        format!(
            "<p class=\"small\">{}</p>",
            esc(&format!(
                "Заокруглення ({form}): продажі — у менший бік {}, у більший бік {}; \
                 повернення — у менший бік {}, у більший бік {}",
                money(smim),
                money(smip),
                money(smom),
                money(smop)
            ))
        )
    })
}

#[derive(Debug, Deserialize)]
pub(super) struct ZService {
    pub(super) name: String,
    pub(super) sum_in_kop: i64,
    pub(super) sum_out_kop: i64,
}

impl ZTotals {
    pub(super) fn sales(&self) -> i64 {
        self.payments.iter().map(|p| p.sum_in_kop).sum()
    }
    pub(super) fn returns(&self) -> i64 {
        self.payments.iter().map(|p| p.sum_out_kop).sum()
    }
    /// Receipts counted in the shift's turnover: sales + returns.
    fn receipts(&self) -> u64 {
        self.sell_count + self.return_count
    }
}

/// A rounded receipt's two entries after `Сума` (the total before rounding): the rounding and
/// the sum to pay.
fn rounding_rows(r: CashRounding) -> String {
    format!(
        "<dt>Заокруглення</dt><dd id=\"rounding\">{}</dd>\
         <dt>До сплати</dt><dd id=\"to-pay\">{}</dd>",
        esc(&money(r.rounding_kop)),
        esc(&money(r.to_pay_kop))
    )
}

/// The shift's totals — the Z aggregation itself; `None` when it cannot be built.
async fn shift_totals(st: &AdminUiState, fiscal_number: &str, s: &ShiftSummary) -> Option<ZTotals> {
    let payload = crate::runtime::ingress::convert::aggregate_z_payload_for_shift(
        &st.inner.main,
        fiscal_number,
        ShiftId::from_bytes(s.shift_id),
    )
    .await
    .map_err(|e| {
        tracing::warn!(target: "prro::admin_ui", error = %e, "shift totals: Z aggregation failed");
    })
    .ok()?;
    serde_json::from_str(&payload.payload_json).ok()
}

/// Cash in the drawer: the closing cash of a CLOSED shift (written at the close edge),
/// otherwise derived now from the opening anchor (`cash_ledger::derive_closing_cash`).
async fn shift_cash(st: &AdminUiState, fiscal_number: &str, s: &ShiftSummary) -> Option<i64> {
    if s.state == "CLOSED" {
        return Some(s.cash_balance_kop);
    }
    crate::services::cash_ledger::derive_closing_cash(
        &st.inner.main,
        fiscal_number,
        ShiftId::from_bytes(s.shift_id),
        s.cash_balance_kop,
    )
    .await
    .ok()
}

fn who(names: &HashMap<String, String>, id: &str) -> String {
    names.get(id).cloned().unwrap_or_else(|| id.to_string())
}

fn opt_money(v: Option<i64>) -> String {
    v.map(|k| esc(&money(k))).unwrap_or_else(|| "—".to_string())
}

/// The change a stored payment leg gave (`rm`; absent when none).
fn change_of(p: &serde_json::Value) -> Option<i64> {
    p.get("rm").and_then(|v| v.as_i64())
}

// ───────────────────────────── shifts list ─────────────────────────────

/// `GET /kasa/:fn/zminy` — the register's shifts, newest first.
pub(super) async fn shifts(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let names = match cashier_names(&st).await {
        Ok(o) => active_names(&o),
        Err(r) => return r,
    };
    let page_no = paging::page_number(&q, 100_000);
    let (limit, offset) = paging::window(page_no, SHIFTS_PAGE_SIZE);
    let mut rows =
        match register_views::shifts_page(&st.inner.main, &fiscal_number, limit, offset).await {
            Ok(r) => r,
            Err(e) => return internal_error("shifts", &e),
        };
    let has_older = paging::cut(&mut rows, SHIFTS_PAGE_SIZE);
    let f = esc(&fiscal_number);
    let mut body = format!(
        "{}<h1>Зміни каси</h1>",
        html::register_head(&fiscal_number, RegisterTab::Ledger)
    );
    if rows.is_empty() {
        body.push_str("<p class=\"empty\">Змін ще не було.</p>");
    } else {
        body.push_str(
            "<div class=\"table-wrap\"><table><thead><tr><th class=\"num\">Z №</th><th>Стан</th>\
             <th>Відкрито</th><th>Закрито</th><th class=\"num\">Чеків</th>\
             <th class=\"num\">Продажі</th><th class=\"num\">Повернення</th>\
             <th class=\"num\">Готівка</th></tr></thead><tbody>",
        );
        for s in &rows {
            let totals = shift_totals(&st, &fiscal_number, s).await;
            let cash = shift_cash(&st, &fiscal_number, s).await;
            body.push_str(&shift_row(&fiscal_number, s, totals.as_ref(), cash, &names));
        }
        body.push_str("</tbody></table></div>");
    }
    body.push_str(&paging::links(
        &format!("/kasa/{f}/zminy"),
        page_no,
        has_older,
    ));
    signed_in_page(
        &st,
        &sess,
        &format!("Зміни каси {fiscal_number}"),
        false,
        &body,
    )
    .await
}

fn opened_closed(s: &ShiftSummary, names: &HashMap<String, String>) -> (String, String) {
    let opened = format!(
        "{}<div class=\"small\">{}</div>",
        esc(&s
            .opened_at
            .as_deref()
            .map(kyiv_str)
            .unwrap_or_else(|| "—".into())),
        esc(&who(names, &s.opened_by_cashier_id))
    );
    let closed = match &s.closed_at {
        Some(t) => format!(
            "{}<div class=\"small\">{}</div>",
            esc(&kyiv_str(t)),
            esc(&who(
                names,
                s.closed_by_cashier_id
                    .as_deref()
                    .unwrap_or(&s.opened_by_cashier_id)
            ))
        ),
        None => "—".to_string(),
    };
    (opened, closed)
}

fn shift_row(
    fiscal_number: &str,
    s: &ShiftSummary,
    totals: Option<&ZTotals>,
    cash: Option<i64>,
    names: &HashMap<String, String>,
) -> String {
    let (word, tone) = glossary::shift_state(&s.state).unwrap_or(("невідомий стан", Tone::Warn));
    let (opened, closed) = opened_closed(s, names);
    format!(
        "<tr><td class=\"num\"><a href=\"/kasa/{}/zmina/{}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td>\
         <td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
        esc(fiscal_number),
        esc(&hex(&s.shift_id)),
        s.z_report_number
            .map(|z| z.to_string())
            .unwrap_or_else(|| "відкрити".to_string()),
        badge(word, tone),
        opened,
        closed,
        totals
            .map(|t| t.receipts().to_string())
            .unwrap_or_else(|| "—".into()),
        opt_money(totals.map(ZTotals::sales)),
        opt_money(totals.map(ZTotals::returns)),
        opt_money(cash),
    )
}

// ───────────────────────────── one shift ─────────────────────────────

/// The number a document is known by: the tax service's fiscal number, else (issued
/// offline) its offline code — never our ordinal.
fn number_html(d: &DocumentView) -> String {
    match (&d.server_fiscal_no, d.offline_origin) {
        (Some(n), _) => format!("<span class=\"mono\">{}</span>", esc(n)),
        (None, true) => offline_code_html(d.offline_code.as_deref()),
        (None, false) => "—".to_string(),
    }
}

/// The document's state in words — or that it will never be delivered: the tax service no longer
/// holds the register.
pub(super) fn doc_state_word(d: &DocumentView) -> (&'static str, Tone) {
    if d.undelivered_for_good {
        return ("не передано — касу знято з обліку", Tone::Bad);
    }
    glossary::doc_state(&d.state, d.offline_origin, d.ruled_out)
        .unwrap_or(("невідомий стан", Tone::Warn))
}

fn doc_state_badge(d: &DocumentView) -> String {
    let (w, t) = doc_state_word(d);
    badge(w, t)
}

/// `GET /kasa/:fn/zmina/:shift` — one shift and its documents.
pub(super) async fn shift(
    State(st): State<AdminUiState>,
    Path((fiscal_number, shift_hex)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let Some(shift_id) = unhex16(&shift_hex) else {
        return not_found(&sess.csrf, "Такої зміни немає.");
    };
    let s = match register_views::shift(&st.inner.main, &fiscal_number, &shift_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return not_found(&sess.csrf, "Такої зміни немає."),
        Err(e) => return internal_error("shift", &e),
    };
    let names = match cashier_names(&st).await {
        Ok(o) => active_names(&o),
        Err(r) => return r,
    };
    let docs =
        match register_views::shift_documents(&st.inner.main, &fiscal_number, &shift_id).await {
            Ok(d) => d,
            Err(e) => return internal_error("shift_documents", &e),
        };
    let totals = shift_totals(&st, &fiscal_number, &s).await;
    let cash = shift_cash(&st, &fiscal_number, &s).await;
    let f = esc(&fiscal_number);
    let (word, tone) = glossary::shift_state(&s.state).unwrap_or(("невідомий стан", Tone::Warn));
    let (opened, closed) = opened_closed(&s, &names);
    let title = match s.z_report_number {
        Some(z) => format!("Зміна (Z №{z})"),
        None => "Зміна".to_string(),
    };
    let mut body = format!(
        "{}<h1>{}</h1>\
         <section class=\"card\"><dl><dt>Стан</dt><dd>{}</dd><dt>Відкрито</dt><dd>{opened}</dd>\
         <dt>Закрито</dt><dd>{closed}</dd><dt>Чеків</dt><dd>{}</dd><dt>Продажі</dt><dd>{}</dd>\
         <dt>Повернення</dt><dd>{}</dd><dt>Готівка в касі</dt><dd>{}</dd></dl>",
        html::register_head(&fiscal_number, RegisterTab::Ledger),
        esc(&title),
        badge(word, tone),
        totals
            .as_ref()
            .map(|t| t.receipts().to_string())
            .unwrap_or_else(|| "—".into()),
        opt_money(totals.as_ref().map(ZTotals::sales)),
        opt_money(totals.as_ref().map(ZTotals::returns)),
        opt_money(cash),
    );
    if let Some(t) = &totals {
        if !t.payments.is_empty() {
            body.push_str("<p class=\"small\">За формами оплати: ");
            let parts: Vec<String> = t
                .payments
                .iter()
                .map(|p| {
                    esc(&format!(
                        "{} — продажі {}, повернення {}",
                        p.name,
                        money(p.sum_in_kop),
                        money(p.sum_out_kop)
                    ))
                })
                .collect();
            body.push_str(&parts.join("; "));
            body.push_str("</p>");
        }
        for p in &t.payments {
            if let Some(line) = rounding_line(&p.name, [p.smim, p.smip, p.smom, p.smop]) {
                body.push_str(&line);
            }
        }
        for sv in &t.service_sums {
            body.push_str(&format!(
                "<p class=\"small\">{}</p>",
                esc(&format!(
                    "{}: внесено {}, вилучено {}",
                    sv.name,
                    money(sv.sum_in_kop),
                    money(sv.sum_out_kop)
                ))
            ));
        }
    }
    body.push_str("</section><h2>Документи зміни</h2>");
    if docs.is_empty() {
        body.push_str("<p class=\"empty\">Документів немає.</p>");
    } else {
        body.push_str(
            "<div class=\"table-wrap\"><table><thead><tr><th class=\"num\">№</th><th>Час</th>\
             <th>Документ</th><th class=\"num\">Сума</th><th>Фіскальний номер</th><th>Стан</th>\
             <th></th></tr></thead><tbody>",
        );
        for d in &docs {
            body.push_str(&format!(
                "<tr><td class=\"num\"><a href=\"/kasa/{f}/chek/{id}\">{}</a></td><td>{}</td><td>{}</td>\
                 <td class=\"num\">{}</td><td>{}</td><td>{}</td>\
                 <td><a href=\"/kasa/{f}/chek/{id}/druk\">Друк</a></td></tr>",
                d.lnd,
                esc(&kyiv_str(&d.business_ts)),
                esc(glossary::doc_type(&d.doc_type).unwrap_or(&d.doc_type)),
                opt_money(d.total_sum_kop),
                number_html(d),
                doc_state_badge(d),
                id = esc(&hex(&d.document_id)),
            ));
        }
        body.push_str("</tbody></table></div>");
    }
    signed_in_page(&st, &sess, &title, false, &body).await
}

// ───────────────────────────── one receipt ─────────────────────────────

/// One row of `convert::receipt_tax_summaries_json`.
#[derive(Debug, Deserialize)]
struct TaxRow {
    tx: i64,
    #[serde(default)]
    txpr: String,
    #[serde(default)]
    smi: i64,
    #[serde(default)]
    smo: i64,
    #[serde(default)]
    txi: i64,
    #[serde(default)]
    txo: i64,
}

/// The explanation under a receipt's number (presentation only), with the receipt's check link
/// in the tax service's cabinet when it has one (the QR content, `prro_print::link_for`).
fn number_note(d: &DocumentView, check_link: Option<&str>) -> String {
    let link = check_link
        .map(|l| {
            format!(
                "<div class=\"small\"><a href=\"{}\" rel=\"noreferrer\" target=\"_blank\" \
                 id=\"check-link\">Чек у кабінеті ДПС →</a></div>",
                esc(l)
            )
        })
        .unwrap_or_default();
    match (&d.server_fiscal_no, d.offline_origin) {
        (Some(_), _) => link,
        (None, true) => format!(
            "<div class=\"small\">офлайн-номер (код ДПС); фіскального номера ДПС ще немає</div>{link}"
        ),
        (None, false) => String::new(),
    }
}

/// The turnover and tax a tax row means for THIS receipt: the sales columns of a sale,
/// the returns columns of a return.
fn tax_amounts(dt: DocType, t: &TaxRow) -> (i64, i64) {
    if dt == DocType::Return {
        (t.smo, t.txo)
    } else {
        (t.smi, t.txi)
    }
}

/// The totals rows of the period report: (sales, returns) over the payment forms, and
/// (sales turnover, returns turnover, sales tax, returns tax) over the tax groups.
fn period_totals(r: &crate::services::period_report::PeriodReport) -> ([i64; 2], [i64; 4]) {
    let mut pay = [0i64; 2];
    for p in &r.payments {
        pay[0] = pay[0].saturating_add(p.sum_in_kop);
        pay[1] = pay[1].saturating_add(p.sum_out_kop);
    }
    let mut tax = [0i64; 4];
    for t in &r.tax_summaries {
        for (acc, v) in tax.iter_mut().zip([t.smi, t.smo, t.txi, t.txo]) {
            *acc = acc.saturating_add(v);
        }
    }
    (pay, tax)
}

/// A snapshot taken `age_secs` ago is late when older than two backup intervals plus five
/// minutes (one missed tick is tolerated, two are not).
pub(super) fn backup_is_late(age_secs: i64, interval_secs: i64) -> bool {
    age_secs > interval_secs.saturating_mul(2).saturating_add(300)
}

fn receipt_doc_type(t: &str) -> Option<DocType> {
    match t {
        "SELL" => Some(DocType::Sell),
        "RETURN" => Some(DocType::Return),
        _ => None,
    }
}

/// `GET /kasa/:fn/chek/:doc` — one document: items, payments, taxes, numbers.
pub(super) async fn receipt(
    State(st): State<AdminUiState>,
    Path((fiscal_number, doc_hex)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let Some(doc_id) = unhex16(&doc_hex) else {
        return not_found(&sess.csrf, "Такого документа немає.");
    };
    let d = match register_views::document(&st.inner.main, &fiscal_number, &doc_id).await {
        Ok(Some(d)) => d,
        Ok(None) => return not_found(&sess.csrf, "Такого документа немає."),
        Err(e) => return internal_error("document", &e),
    };
    let names = match cashier_names(&st).await {
        Ok(o) => active_names(&o),
        Err(r) => return r,
    };
    let f = esc(&fiscal_number);
    let kind = glossary::doc_type(&d.doc_type).unwrap_or(&d.doc_type);
    let mut body = html::register_head(&fiscal_number, RegisterTab::Ledger);
    if let Some(sid) = &d.shift_id {
        body.push_str(&format!(
            "<p class=\"back\"><a href=\"/kasa/{f}/zmina/{}\">← Зміна</a></p>",
            esc(&hex(sid))
        ));
    }
    // The check link of the printed form (read-only; none when the document has no printed form).
    // The link is the document's own (its number, time, sum, hash): the document view alone,
    // not the printing profile (whose header needs the document's header snapshot, migration
    // 056).
    let check_link = print_view::document_view(
        &st.inner.main,
        &st.inner.secure,
        &fiscal_number,
        &Selector::Id(doc_id),
    )
    .await
    .ok()
    .and_then(|doc| prro_print::link_for(&doc, &fiscal_number));
    let number_line = format!(
        "{}{}",
        number_html(&d),
        number_note(&d, check_link.as_deref())
    );
    body.push_str(&format!(
        "<p><a class=\"btn secondary\" id=\"print\" href=\"/kasa/{f}/chek/{}/druk\">Друк</a></p>",
        esc(&hex(&d.document_id))
    ));
    body.push_str(&format!(
        "<h1>{} № {}</h1><section class=\"card\"><dl><dt>Час</dt><dd>{}</dd><dt>Стан</dt><dd>{}</dd>\
         <dt>Фіскальний номер</dt><dd>{number_line}</dd><dt>Сума</dt><dd>{}</dd>{}{}</dl></section>",
        esc(kind),
        d.lnd,
        esc(&kyiv_str(&d.business_ts)),
        doc_state_badge(&d),
        opt_money(d.total_sum_kop),
        cash_rounding_of(&d.payload_json)
            .map(rounding_rows)
            .unwrap_or_default(),
        d.signed_by_cashier_id
            .as_deref()
            .map(|c| format!("<dt>Касир</dt><dd>{}</dd>", esc(&who(&names, c))))
            .unwrap_or_default(),
    ));

    let payload: serde_json::Value =
        serde_json::from_str(&d.payload_json).unwrap_or(serde_json::Value::Null);
    if let Some(items) = payload.get("items").and_then(|v| v.as_array()) {
        body.push_str(
            "<h2>Товари</h2><div class=\"table-wrap\"><table><thead><tr><th>Назва</th>\
             <th>Кількість</th><th>Ціна</th><th>Сума</th><th>УКТЗЕД</th><th>Акцизні марки</th>\
             </tr></thead><tbody>",
        );
        for it in items {
            let s = |k: &str| it.get(k).and_then(|v| v.as_str()).unwrap_or("");
            let n = |k: &str| it.get(k).and_then(|v| v.as_i64());
            let stamps: Vec<String> = it
                .get("excise_stamps")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .map(|x| format!("<div class=\"mono\">{}</div>", esc(x)))
                        .collect()
                })
                .unwrap_or_default();
            // The item's barcode, when one is stored, beside its UKTZED code — labelled as the
            // receipt prints it («ШК»); a blank one is none (as in print).
            let barcode = Some(s("barcode"))
                .filter(|b| !b.trim().is_empty())
                .map(|b| format!("<div>ШК {}</div>", esc(b)))
                .unwrap_or_default();
            body.push_str(&format!(
                "<tr><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td>\
                 <td class=\"num\">{}</td><td class=\"mono\">{}{}</td><td>{}</td></tr>",
                esc(s("name")),
                esc(&n("quantity_thousandths")
                    .map(format_qty)
                    .unwrap_or_default()),
                opt_money(n("price_kop")),
                opt_money(n("sum_kop")),
                esc(s("uktzed")),
                barcode,
                stamps.join("")
            ));
        }
        body.push_str("</tbody></table></div>");
    }
    if let Some(pays) = payload.get("payments").and_then(|v| v.as_array()) {
        // A receipt paid with change: the legs' sums are what was handed over, so the column
        // says so, and the leg the change was given from carries it (`rm`).
        let with_change = pays.iter().any(|p| change_of(p).is_some());
        body.push_str(&format!(
            "<h2>Оплата</h2><div class=\"table-wrap\"><table><thead><tr><th>Форма</th>\
             <th>{}</th><th>Дані картки / термінала</th></tr></thead><tbody>",
            if with_change {
                "Отримано"
            } else {
                "Сума"
            }
        ));
        for p in pays {
            let slip: Vec<String> = ["pa", "pb", "pc", "pd", "pe", "psnm", "rrn"]
                .into_iter()
                .filter_map(|k| {
                    let v = p.get(k)?.as_str()?;
                    Some(format!(
                        "<div class=\"small\">{}: {}</div>",
                        esc(glossary::slip_field(k).unwrap_or(k)),
                        esc(v)
                    ))
                })
                .collect();
            body.push_str(&format!(
                "<tr><td>{}</td><td class=\"num\">{}{}</td><td>{}</td></tr>",
                esc(p.get("name").and_then(|v| v.as_str()).unwrap_or("")),
                opt_money(p.get("sum_kop").and_then(|v| v.as_i64())),
                change_of(p)
                    .map(|rm| format!("<div class=\"small\">Решта: {}</div>", esc(&money(rm))))
                    .unwrap_or_default(),
                slip.join("")
            ));
        }
        body.push_str("</tbody></table></div>");
    }
    if let Some(dt) = receipt_doc_type(&d.doc_type) {
        match crate::runtime::ingress::convert::receipt_tax_summaries_json(
            &st.inner.main,
            dt,
            &d.payload_json,
            d.signing_config_snapshot_id,
        )
        .await
        .ok()
        .and_then(|j| serde_json::from_str::<Vec<TaxRow>>(&j).ok())
        {
            Some(rows) if !rows.is_empty() => {
                body.push_str(
                    "<h2>Податки</h2><div class=\"table-wrap\"><table><thead><tr><th>Група</th>\
                     <th>Ставка</th><th>Обіг</th><th>Податок</th></tr></thead><tbody>",
                );
                for t in rows {
                    let (turnover, tax) = tax_amounts(dt, &t);
                    body.push_str(&format!(
                        "<tr><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td>\
                         <td class=\"num\">{}</td></tr>",
                        t.tx,
                        esc(&if t.txpr.is_empty() { "—".to_string() } else { format!("{}%", t.txpr) }),
                        esc(&money(turnover)),
                        esc(&money(tax)),
                    ));
                }
                body.push_str("</tbody></table></div>");
            }
            Some(_) => body.push_str("<h2>Податки</h2><p class=\"small\">Без податкових груп.</p>"),
            None => body.push_str(
                "<h2>Податки</h2><p class=\"small\">Податки цього чека не вдалося вивести.</p>",
            ),
        }
    } else if payload.get("items").is_none() {
        let summary = payload_summary(Some(&d.payload_json));
        if !summary.is_empty() {
            body.push_str(&format!(
                "<h2>Зміст</h2><p class=\"small\">{}</p>",
                esc(&summary)
            ));
        }
    }
    let kinds =
        match register_views::document_file_kinds(&st.inner.main, &fiscal_number, &doc_id).await {
            Ok(k) => k,
            Err(e) => return internal_error("document_files", &e),
        };
    body.push_str(&files_section(&fiscal_number, &doc_hex, &d, &kinds));
    signed_in_page(&st, &sess, &format!("{kind} № {}", d.lnd), false, &body).await
}

/// A stored file of a document the receipt page offers: (path segment, `document_files.kind`,
/// content type, file name prefix, extension).
const RECEIPT_FILES: [(&str, &str, &str, &str, &str); 2] = [
    ("xml", "PAYLOAD_XML", "application/xml", "dokument", "xml"),
    (
        "kvytantsiia",
        "KVT1_RAW",
        "application/pkcs7-signature",
        "kvytantsiia",
        "p7s",
    ),
];

/// [`no_reply_reason`] of a stored document; one that will never be delivered says so.
fn why_no_reply(d: &DocumentView) -> &'static str {
    if d.undelivered_for_good {
        return "документ не передано в ДПС: касу знято з обліку, квитанції не буде";
    }
    no_reply_reason(&d.state, d.ruled_out)
}

/// Why a document holds no tax-service reply, by its state. `ruled_out` — a person ruled it "not
/// accepted" (`fiscal_documents::is_ruled_out`): said as the page's badge says it
/// ([`glossary::doc_state`]), nobody is waited for.
fn no_reply_reason(state: &str, ruled_out: bool) -> &'static str {
    if ruled_out {
        return "не прийнято — рішення ухвалено, квитанції не буде";
    }
    match state {
        "OFFLINE_LOCAL_ACK" => {
            "офлайн-документ ще не передано в ДПС — квитанції поки немає; вона з'явиться, коли \
             служба дошле документ і ДПС його підтвердить"
        }
        "PREPARED" | "SIGNED" | "ENCRYPTED" | "SENDING" | "SENT" | "ERROR_RETRYABLE" => {
            "ДПС ще не підтвердила документ — квитанції поки немає"
        }
        "REJECTED" => "ДПС документ не прийняла — квитанції немає (причина — у журналі каси)",
        "CANCELLED" | "ABORTED" => "документ не видано — квитанції немає",
        "REQUIRES_MANUAL_RECONCILIATION" => "документ чекає ручної звірки — квитанції немає",
        _ => "квитанцію ДПС для цього документа не збережено",
    }
}

/// The receipt page's "Файли" block: the document's XML and the tax service's reply, as
/// downloads when held, else why not.
fn files_section(fiscal_number: &str, doc_hex: &str, d: &DocumentView, kinds: &[String]) -> String {
    let has = |kind: &str| kinds.iter().any(|k| k == kind);
    let link = |seg: &str, label: &str| {
        format!(
            "<a href=\"/kasa/{}/chek/{}/{}\">{}</a>",
            esc(fiscal_number),
            esc(doc_hex),
            esc(seg),
            esc(label)
        )
    };
    let xml = if has("PAYLOAD_XML") {
        link("xml", "Завантажити XML документа")
    } else {
        esc("XML немає: документ ще не підписано")
    };
    let reply = if has("KVT1_RAW") {
        link("kvytantsiia", "Завантажити квитанцію ДПС (.p7s)")
    } else {
        esc(why_no_reply(d))
    };
    format!(
        "<h2>Файли</h2><section class=\"card\"><dl><dt>XML документа</dt><dd>{xml}</dd>\
         <dt>Відповідь ДПС</dt><dd>{reply}</dd></dl><p class=\"small\">XML — документ у тому \
         вигляді, в якому його підписано; він зберігається з моменту підпису для кожного \
         документа, онлайн і офлайн. Квитанція ДПС — підписана відповідь податкової, її \
         зберігають, щойно ДПС підтвердила документ (для офлайн-документа — після досилання).</p>\
         </section>"
    )
}

/// `GET /kasa/:fn/chek/:doc/:file` — a stored file of the document as a download
/// ([`RECEIPT_FILES`]): `xml` — the document's XML, `kvytantsiia` — the tax service's reply.
pub(super) async fn receipt_file(
    State(st): State<AdminUiState>,
    Path((fiscal_number, doc_hex, file)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let Some((_, kind, content_type, prefix, ext)) =
        RECEIPT_FILES.iter().find(|(seg, ..)| *seg == file)
    else {
        return not_found(&sess.csrf, "Такого файлу немає.");
    };
    let Some(doc_id) = unhex16(&doc_hex) else {
        return not_found(&sess.csrf, "Такого документа немає.");
    };
    let d = match register_views::document(&st.inner.main, &fiscal_number, &doc_id).await {
        Ok(Some(d)) => d,
        Ok(None) => return not_found(&sess.csrf, "Такого документа немає."),
        Err(e) => return internal_error("document", &e),
    };
    let content =
        match register_views::document_file(&st.inner.main, &fiscal_number, &doc_id, kind).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                let why = if *kind == "PAYLOAD_XML" {
                    "XML цього документа немає: документ ще не підписано."
                } else {
                    why_no_reply(&d)
                };
                return not_found(&sess.csrf, why);
            }
            Err(e) => return internal_error("document_files", &e),
        };
    // A safe file name: the register's digits and letters only, and the local number.
    let safe_fn: String = fiscal_number
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let disposition = format!(
        "attachment; filename=\"{prefix}-{safe_fn}-{}.{ext}\"",
        d.lnd
    );
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                (*content_type).to_string(),
            ),
            (axum::http::header::CONTENT_DISPOSITION, disposition),
        ],
        content,
    )
        .into_response()
}

// ───────────────────────────── period report ─────────────────────────────

/// The refusal of a period's dates.
pub(super) const PERIOD_DATES_FORMAT: &str = "Дати мають бути у форматі РРРР-ММ-ДД.";

/// The period of `?from=YYYY-MM-DD&to=YYYY-MM-DD` — a missing or empty date is today (Kyiv);
/// `None` when a date is malformed. Shared by the period-report page and its print page.
pub(super) fn period_days(
    st: &AdminUiState,
    q: &HashMap<String, String>,
) -> Option<(NaiveDate, NaiveDate)> {
    let today = now(st).with_timezone(&chrono_tz::Europe::Kiev).date_naive();
    let day = |k: &str| -> Option<NaiveDate> {
        match q.get(k).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            None => Some(today),
            Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d").ok(),
        }
    };
    Some((day("from")?, day("to")?))
}

/// `GET /kasa/:fn/zvit?from=YYYY-MM-DD&to=YYYY-MM-DD` — `prro period-report` on screen.
pub(super) async fn period(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let Some((from, to)) = period_days(&st, &q) else {
        return bad_request(&sess.csrf, PERIOD_DATES_FORMAT);
    };
    let f = esc(&fiscal_number);
    let mut body = format!(
        "{head}<h1>Звіт за період</h1>\
         <form method=\"get\" action=\"/kasa/{f}/zvit\" class=\"row-form\">\
         <div><label for=\"from\">з (дата за Києвом)</label><input id=\"from\" name=\"from\" type=\"date\" value=\"{from}\"></div>\
         <div><label for=\"to\">по</label><input id=\"to\" name=\"to\" type=\"date\" value=\"{to}\"></div>\
         <div><button type=\"submit\">Показати</button></div>\
         <div><a class=\"btn secondary\" id=\"print\" href=\"/kasa/{f}/zvit/druk?from={from}&amp;to={to}\">Друк звіту</a></div></form>",
        head = html::register_head(&fiscal_number, RegisterTab::Period),
        from = esc(&from.to_string()),
        to = esc(&to.to_string()),
    );
    let report = match crate::services::period_report::period_report(
        &st.inner.main,
        &fiscal_number,
        from,
        to,
    )
    .await
    {
        Ok(r) => r,
        Err(crate::services::period_report::PeriodReportError::InvertedPeriod { .. }) => {
            return bad_request(&sess.csrf, "Кінець періоду раніше за його початок.");
        }
        Err(e) => return internal_error("period_report", &e),
    };
    body.push_str(&format!(
        "<section class=\"card\"><dl><dt>Z-звітів</dt><dd>{}</dd><dt>Чеків продажу</dt><dd>{}</dd>\
         <dt>Чеків повернення</dt><dd>{}</dd></dl></section>",
        report.z_count, report.sell_count, report.return_count
    ));
    if !report.z_reports.is_empty() {
        body.push_str(
            "<h2>Z-звіти</h2><div class=\"table-wrap\"><table><thead><tr><th class=\"num\">Z №</th>\
             <th>Дата</th><th>Номер документа</th></tr></thead><tbody>",
        );
        for z in &report.z_reports {
            // The number by the document itself: the tax service's, else its offline code —
            // `PeriodZ::fiscal_number_of_document` falls back to our ordinal, never shown.
            let number = match register_views::document_by_lnd(
                &st.inner.main,
                &fiscal_number,
                z.local_number,
            )
            .await
            {
                Ok(Some(d)) => number_html(&d),
                _ => "—".to_string(),
            };
            body.push_str(&format!(
                "<tr><td class=\"num\">{}</td><td>{}</td><td>{}</td></tr>",
                z.z_report_number
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into()),
                esc(&z.date),
                number
            ));
        }
        body.push_str("</tbody></table></div>");
    }
    body.push_str(
        "<h2>За формами оплати</h2><div class=\"table-wrap\"><table><thead><tr><th>Форма</th>\
         <th class=\"num\">Продажі</th><th class=\"num\">Повернення</th></tr></thead><tbody>",
    );
    let ([pin, pout], sums) = period_totals(&report);
    for p in &report.payments {
        body.push_str(&format!(
            "<tr><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            esc(&p.name),
            esc(&money(p.sum_in_kop)),
            esc(&money(p.sum_out_kop))
        ));
    }
    body.push_str(&format!(
        "<tr><th>Разом</th><th class=\"num\">{}</th><th class=\"num\">{}</th></tr></tbody></table></div>",
        esc(&money(pin)),
        esc(&money(pout))
    ));
    for p in &report.payments {
        if let Some(line) = rounding_line(&p.name, [p.smim, p.smip, p.smom, p.smop]) {
            body.push_str(&line);
        }
    }
    body.push_str(
        "<h2>За податковими групами</h2><div class=\"table-wrap\"><table><thead><tr>\
         <th class=\"num\">Група</th><th class=\"num\">Ставка</th><th class=\"num\">Обіг продажів</th>\
         <th class=\"num\">Обіг повернень</th><th class=\"num\">Податок з продажів</th>\
         <th class=\"num\">Податок з повернень</th></tr></thead><tbody>",
    );
    for t in &report.tax_summaries {
        body.push_str(&format!(
            "<tr><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td>\
             <td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            t.tx,
            esc(&if t.txpr.is_empty() {
                "—".to_string()
            } else {
                format!("{}%", t.txpr)
            }),
            esc(&money(t.smi)),
            esc(&money(t.smo)),
            esc(&money(t.txi)),
            esc(&money(t.txo))
        ));
    }
    body.push_str(&format!(
        "<tr><th colspan=\"2\">Разом</th><th class=\"num\">{}</th><th class=\"num\">{}</th>\
         <th class=\"num\">{}</th><th class=\"num\">{}</th></tr></tbody></table></div>",
        esc(&money(sums[0])),
        esc(&money(sums[1])),
        esc(&money(sums[2])),
        esc(&money(sums[3]))
    ));
    for s in &report.service_cash {
        body.push_str(&format!(
            "<p class=\"small\">{}</p>",
            esc(&format!(
                "Службові: {} — внесено {}, вилучено {}",
                s.name,
                money(s.sum_in_kop),
                money(s.sum_out_kop)
            ))
        ));
    }
    if let Some(a) = &report.cash_advances {
        body.push_str(&format!(
            "<p class=\"small\">{}</p>",
            esc(&format!(
                "Видача готівки за карткою: {} операцій на {}",
                a.count,
                money(a.sum_kop)
            ))
        ));
    }
    body.push_str(
        "<p class=\"small\">Ті самі числа, що й у команді «prro period-report»: сума Z-звітів \
         періоду.</p>",
    );
    signed_in_page(
        &st,
        &sess,
        &format!("Звіт за період — каса {fiscal_number}"),
        false,
        &body,
    )
    .await
}

// ───────────────────────────── backups ─────────────────────────────

/// The overview's backup block: the last snapshot of each database (from the snapshot
/// files the backup loop keeps — a file exists only after its integrity check passed).
pub(super) fn backup_section(st: &AdminUiState, now: DateTime<Utc>) -> String {
    let Some(cfg) = &st.inner.backup else {
        return String::new();
    };
    let mut out = String::from("<h2>Резервні копії</h2><section class=\"card\">");
    if !cfg.enabled {
        out.push_str(&format!(
            "<p>{}</p></section>",
            badge("резервне копіювання вимкнене", Tone::Warn)
        ));
        return out;
    }
    let interval = i64::try_from(cfg.interval_seconds).unwrap_or(i64::MAX / 4);
    out.push_str("<dl>");
    for (label, title) in [("main", "Основна база"), ("secure", "Захищена база")]
    {
        let line = match crate::db::backup::latest_snapshot(&cfg.dir, label) {
            None => badge("копій ще немає", Tone::Warn),
            Some((stamp, bytes)) => {
                let at = stamp.and_utc();
                let late = backup_is_late((now - at).num_seconds(), interval);
                let word = if late {
                    "давно не було нової копії — перевірте місце на диску і журнал служби"
                } else {
                    "гаразд"
                };
                format!(
                    "{} <span class=\"small\">{} · {} КБ</span>",
                    badge(word, if late { Tone::Bad } else { Tone::Ok }),
                    esc(&kyiv(at)),
                    bytes / 1024
                )
            }
        };
        out.push_str(&format!("<dt>{title}</dt><dd>{line}</dd>"));
    }
    out.push_str(&format!(
        "</dl><p class=\"small\">Копія робиться кожні {} хв.</p></section>",
        interval / 60
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unhex16_round_trip_and_refusals() {
        let id = [0xABu8; 16];
        assert_eq!(unhex16(&hex(&id)), Some(id));
        assert_eq!(unhex16("ab"), None);
        assert_eq!(unhex16(&"zz".repeat(16)), None);
    }

    fn tax(smi: i64, smo: i64, txi: i64, txo: i64) -> TaxRow {
        TaxRow {
            tx: 1,
            txpr: "20.00".into(),
            smi,
            smo,
            txi,
            txo,
        }
    }

    #[test]
    fn a_receipt_shows_the_columns_of_its_own_kind() {
        let t = tax(12_000, 3_000, 2_000, 500);
        assert_eq!(tax_amounts(DocType::Sell, &t), (12_000, 2_000));
        assert_eq!(tax_amounts(DocType::Return, &t), (3_000, 500));
    }

    #[test]
    fn receipt_kinds_with_taxes() {
        assert_eq!(receipt_doc_type("SELL"), Some(DocType::Sell));
        assert_eq!(receipt_doc_type("RETURN"), Some(DocType::Return));
        assert_eq!(receipt_doc_type("Z_REPORT"), None);
    }

    #[test]
    fn shift_receipts_are_sales_plus_returns() {
        let z = ZTotals {
            payments: vec![
                ZPayment {
                    name: "a".into(),
                    sum_in_kop: 700,
                    sum_out_kop: 100,
                    ..ZPayment::default()
                },
                ZPayment {
                    name: "b".into(),
                    sum_in_kop: 300,
                    sum_out_kop: 0,
                    ..ZPayment::default()
                },
            ],
            service_sums: vec![],
            sell_count: 5,
            return_count: 2,
        };
        assert_eq!((z.sales(), z.returns(), z.receipts()), (1_000, 100, 7));
    }

    /// Late = older than 2 intervals + 5 minutes; exactly at the bound is not late.
    #[test]
    fn backup_lateness_boundary() {
        assert!(!backup_is_late(600, 3600));
        assert!(!backup_is_late(7_500, 3600));
        assert!(backup_is_late(7_501, 3600));
        assert!(backup_is_late(86_400, 3600));
        assert!(!backup_is_late(0, 0));
        assert!(backup_is_late(301, 0));
    }

    /// Why a document has no tax-service reply, state by state: a document still on its way says
    /// "not confirmed yet" — not the fallback "not stored", which would read as a lost reply.
    #[test]
    fn the_missing_reply_is_explained_by_the_documents_state() {
        let no_reply_reason = |state| super::no_reply_reason(state, false);
        for state in [
            "PREPARED",
            "SIGNED",
            "ENCRYPTED",
            "SENDING",
            "SENT",
            "ERROR_RETRYABLE",
        ] {
            assert_eq!(
                no_reply_reason(state),
                "ДПС ще не підтвердила документ — квитанції поки немає",
                "{state}"
            );
        }
        assert!(no_reply_reason("OFFLINE_LOCAL_ACK").starts_with("офлайн-документ ще не передано"));
        assert!(no_reply_reason("REJECTED").starts_with("ДПС документ не прийняла"));
        for state in ["CANCELLED", "ABORTED"] {
            assert_eq!(
                no_reply_reason(state),
                "документ не видано — квитанції немає",
                "{state}"
            );
        }
        assert!(no_reply_reason("REQUIRES_MANUAL_RECONCILIATION").contains("ручної звірки"));
        for state in ["ACK", "KVT1", "KVT2", "чужий стан"] {
            assert_eq!(
                no_reply_reason(state),
                "квитанцію ДПС для цього документа не збережено",
                "{state}"
            );
        }
    }
}
