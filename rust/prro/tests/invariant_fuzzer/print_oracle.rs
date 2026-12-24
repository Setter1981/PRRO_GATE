//! Fuzzer print oracle (2026-12-15) — WHAT IS PRINTED EQUALS WHAT WAS SIGNED.
//!
//! Found in the rehearsal of 2026-12-15: a shift with excise printed `ПОДАТОК 0.00` on its X and
//! Z while the signed Z carried the excise (`DTI`). No oracle could see it — they compare signed
//! documents and ledger rows; nothing compared the paper. This one does, for the whole CLASS:
//! any number on paper that disagrees with the signed document.
//!
//! **How.** Every document the run issued is printed through the reprint route's own builder
//! (`services::printable::view` — the `(Document, RegisterPrint)` that `GET /v1/print/:fn` and the
//! `?print=1` answer lay out — then `printable::block`, so a layout refusal is a failure too). Its
//! own signed bytes (`document_files` `PAYLOAD_XML`, whose sha256 O3 ties to the chain) are read
//! by THIS module's reader, and the expected numbers are taken from them — never from the
//! production code that computes the printed number. The tax LETTER is the one thing the XML does
//! not carry: it is read from the register's tax table by group number (plain SQL).
//!
//! **Identities.** On every printed document: the printed time is the signed `<TS>`; the printed
//! hash (when printed) is the sha256 of the signed bytes; an offline document prints the signed
//! `<MAC ID>` as its number, an online one carries no `ID`.
//! - **Sale / return** — the kind is the signed `<C T>`; every printed line is its `<P>` (`SM`,
//!   `PRC`, `Q`), its adjustment the line's own `<S SM>` − `<D SM>`, its letters the groups'
//!   (`TX`, `TX1`); the printed line sums plus adjustments add up to the printed total; the total
//!   is `<E SM>`; the payment legs are the `<M>` legs in order (class by `T`, `NM`, `SM`); the
//!   change is Σ `<M RM>`; the tax rows are the `<TX>` rows — per group a VAT row (rate `TXPR`,
//!   or the legal wording of groups 8 / 9 / 10; sum `TXSM`) and, when `DTPR` is not zero, a levy
//!   row (rate `DTPR`, sum `DTSM`, named `ПФ` at 7.5 % and `АКЦ.ПОД.` otherwise); none missing,
//!   none extra.
//! - **Service cash in / out** — the amount is `<I SM>` / `<O SM>`. **Cash advance** — `<E SM>`.
//! - **Z** — the number is `<Z NO>`; per direction (sales: `SMI` `TXI` `DTI` `NI`; returns: `SMO`
//!   `TXO` `DTO` `NO`): the receipt count is `<NC>`'s; the payment forms are the `<M>` rows with a
//!   non-zero sum (class by `T`, `NM`, the sum), `ОБІГ` / `ЗАГ. СУМА` their total; per `<TXS>`
//!   row with turnover or tax, a VAT row (turnover `SMI`, tax `TXI`) and, when the row carries
//!   `DTI` (the protocol leaves a zero out), an excise row (turnover `SMI`, tax `DTI`); no other
//!   tax row; **`ПОДАТОК` = Σ over the `<TXS>` rows of `TXI + DTI`** — every VAT and every excise
//!   row printed (the layout crate's "total of the taxes", the rule the 2026-12-15 fix states).
//!   **`НЕ ОБКЛАДАЄТЬСЯ ПДВ`** = the goods' total before the cash rounding (Σ `<M>` `SMI` + `SMIM`
//!   − `SMIP`) less the turnover of the `<TXS>` rows with VAT: not groups 8 / 9 / 10, not a row
//!   whose `TXPR` is zero while its `DTPR` is not (excise only).
//!   No printed returns section ⇒ every signed returns number is zero. Service cash = Σ `<IO>`
//!   `SMI` / `SMO`; the advances are `<EPZ EPC EPSM>`, printed iff signed.
//! - **X** — there is no signed X. It is held against the Z the signer would build from the body
//!   the X shows: the shift's body as the Z aggregates it (`convert::aggregate_z_payload`, which
//!   the X itself prints from) through the signer's own builder
//!   (`stage_sign::z_report_xml_from_json_for_testing`), then the Z identities above. What this
//!   proves is that the printed X and the Z the shift would sign agree; it does not re-derive the
//!   body from the receipts (the Z aggregation oracle does that).
//! - **Period** (at the terminal) — every Z that printed, summed: forms by (`T`, `NM`), tax rows by
//!   group and rates, each Z's `DTI` / `DTO` summed; the count of Z, the first and the last Z's
//!   number and date (`<TS>`).
//!
//! **Which documents must print.** Issued per the ledger's own words (`SENT`, `KVT1`, `KVT2`,
//! `ACK`, `OFFLINE_LOCAL_ACK`): a refusal is a failure. Never a receipt (`PREPARED`, `SIGNED`,
//! `ENCRYPTED`, `REJECTED`, `CANCELLED`, `ABORTED`, `REQUIRES_MANUAL_RECONCILIATION`): printing it
//! is a failure. `SENDING` / `ERROR_RETRYABLE` (an offline document mid-drain prints, an online one
//! does not): `NotIssued` or a print that holds the identities. Kinds production documents as never
//! printed (`X_REPORT`, `SHIFT_CLOSE`, `CASH_WITHDRAWAL`, `print_view::NotPrintable::Kind`) are not
//! asked.
//!
//! **Not covered here** (no signed counterpart): the closing cash (`ГОТІВКА У СЕЙФІ`, from the
//! shift row), an online document's number (the tax service's answer, not in its bytes), the
//! check link / QR, the header (organisation, point, address), the receipt's rounding rows.

use std::collections::BTreeMap;

use chrono::{NaiveDate, Utc};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::services::print_view::{Missing, NotPrintable, PrintViewError, Selector};
use prro::services::printable::{self, PrintBlockError, PrintSource};
use prro_print::{
    DocNumber, Document, LocalDateTime, PayClass, PeriodReport as PrintPeriodReport, Receipt,
    ReportSection, ShiftReport, Stamp, TaxKind, TaxRate,
};

use crate::oracle::Divergence;

/// Issued: a refusal to print is a failure.
const MUST_PRINT: [&str; 5] = ["SENT", "KVT1", "KVT2", "ACK", "OFFLINE_LOCAL_ACK"];
/// Never a receipt: a print is a failure.
const NEVER_PRINT: [&str; 7] = [
    "PREPARED",
    "SIGNED",
    "ENCRYPTED",
    "REJECTED",
    "CANCELLED",
    "ABORTED",
    "REQUIRES_MANUAL_RECONCILIATION",
];
/// The kinds production prints (`print_view::kind_of`).
const PRINTABLE_KINDS: [&str; 9] = [
    "SELL",
    "RETURN",
    "SERVICE_IN",
    "SERVICE_OUT",
    "CASH_ADVANCE_EPZ",
    "Z_REPORT",
    "SHIFT_OPEN",
    "OFFLINE_SESSION_BEGIN",
    "OFFLINE_SESSION_END",
];

fn fail(label: &str, family: &str, detail: String) -> Divergence {
    Divergence(format!(
        "print oracle ({family}): {label} — printed ≠ signed: {detail}"
    ))
}

// ── the signed XML, read here ───────────────────────────────────────────────

/// One element of the signed XML: its name, its attributes (either quote style, entities
/// decoded) and the text right after its start tag.
#[derive(Debug, Clone)]
struct El {
    name: String,
    attrs: BTreeMap<String, String>,
    text: String,
}

impl El {
    fn get(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).map(String::as_str)
    }

    fn int(&self, key: &str) -> Result<Option<i64>, Divergence> {
        match self.get(key) {
            None => Ok(None),
            Some(v) => v.trim().parse::<i64>().map(Some).map_err(|e| {
                Divergence(format!(
                    "print oracle: signed <{} {key}=\"{v}\"> is not an integer: {e}",
                    self.name
                ))
            }),
        }
    }

    fn int0(&self, key: &str) -> Result<i64, Divergence> {
        Ok(self.int(key)?.unwrap_or(0))
    }
}

fn unescape(v: &str) -> String {
    v.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The elements of a signed document, in order. The canonical XML is flat `<TAG A="v" …>` (the
/// offline `<MAC ID='…'>` single-quoted), never self-closing, text only in `<TS>` / `<MAC>`.
fn elements(xml: &str) -> Vec<El> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('>') else {
            break;
        };
        let body = &rest[..close];
        rest = &rest[close + 1..];
        if body.starts_with('/') || body.starts_with('?') || body.starts_with('!') {
            continue;
        }
        let body = body.trim_end_matches('/');
        let name_end = body.find(char::is_whitespace).unwrap_or(body.len());
        let name = body[..name_end].to_string();
        let mut attrs = BTreeMap::new();
        let mut a = body[name_end..].trim_start();
        while let Some(eq) = a.find('=') {
            let key = a[..eq].trim().to_string();
            let after = &a[eq + 1..];
            let Some(quote) = after.chars().next().filter(|q| *q == '"' || *q == '\'') else {
                break;
            };
            let after = &after[1..];
            let Some(end) = after.find(quote) else {
                break;
            };
            attrs.insert(key, unescape(&after[..end]));
            a = after[end + 1..].trim_start();
        }
        let text_end = rest.find('<').unwrap_or(rest.len());
        out.push(El {
            name,
            attrs,
            text: rest[..text_end].to_string(),
        });
    }
    out
}

fn decode(label: &str, bytes: &[u8]) -> Result<Vec<El>, Divergence> {
    let text = prro::xml::cp1251::decode(bytes)
        .ok_or_else(|| Divergence(format!("print oracle: {label} — signed XML is not cp1251")))?;
    Ok(elements(&text))
}

fn first<'a>(els: &'a [El], name: &str) -> Option<&'a El> {
    els.iter().find(|e| e.name == name)
}

// ── shared vocabulary ───────────────────────────────────────────────────────

/// The payment class of `<M T>`: `0` cash, anything else non-cash (protocol 2.1.7).
fn class_of(t: &str) -> PayClass {
    if t.trim() == "0" {
        PayClass::Cash
    } else {
        PayClass::Cashless
    }
}

/// A rate string as a number (`"5.00"`, `"7.5"`); an unreadable one is not zero.
fn rate_value(rate: &str) -> Option<f64> {
    rate.trim().parse::<f64>().ok()
}

fn rate_is_zero(rate: &str) -> bool {
    rate_value(rate) == Some(0.0)
}

/// The printed VAT rate: groups 8 / 9 / 10 by their legal wording, every other group its signed
/// percentage.
fn vat_rate(tx: i64, txpr: &str) -> TaxRate {
    match tx {
        8 => TaxRate::NotSubject,
        9 => TaxRate::WithoutVat,
        10 => TaxRate::NotTaxable,
        _ => TaxRate::Percent(txpr.to_string()),
    }
}

/// The printed levy name: `ПФ` for the 7.5 % levy, `АКЦ.ПОД.` for every other (operator decision
/// 2026-12-13, WebCheck's names).
fn levy_name(dtpr: &str) -> &'static str {
    if rate_value(dtpr) == Some(7.5) {
        "ПФ"
    } else {
        "АКЦ.ПОД."
    }
}

/// `(kind, letter, rate, turnover, tax)` — one tax row, comparable.
type TaxRow = (String, String, String, Option<i64>, i64);

fn letter(letters: &BTreeMap<i64, String>, tx: i64) -> String {
    letters
        .get(&tx)
        .cloned()
        .unwrap_or_else(|| format!("<no letter for group {tx}>"))
}

/// The printed rows of `taxes`, split into (VAT rows, levy rows), each sorted.
fn printed_rows(taxes: &[prro_print::TaxLine], with_turnover: bool) -> (Vec<TaxRow>, Vec<TaxRow>) {
    let (mut vat, mut levy) = (Vec::new(), Vec::new());
    for t in taxes {
        let turnover = with_turnover.then_some(t.turnover_kop);
        let rate = format!("{:?}", t.rate);
        match &t.kind {
            TaxKind::Vat => vat.push((
                "ПДВ".to_string(),
                t.letter.clone(),
                rate,
                turnover,
                t.tax_kop,
            )),
            TaxKind::Levy { name } => {
                levy.push((name.clone(), t.letter.clone(), rate, turnover, t.tax_kop))
            }
        }
    }
    vat.sort();
    levy.sort();
    (vat, levy)
}

fn check_stamp(label: &str, stamp: &Stamp, els: &[El], xml: &[u8]) -> Result<(), Divergence> {
    let ts = first(els, "TS")
        .map(|e| e.text.trim().to_string())
        .ok_or_else(|| fail(label, "time", "the signed XML has no <TS>".into()))?;
    let LocalDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    } = stamp.issued_at;
    let printed = format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}");
    if printed != ts {
        return Err(fail(
            label,
            "time",
            format!("printed {printed}, signed <TS> {ts}"),
        ));
    }
    if let Some(h) = &stamp.doc_hash_hex {
        let signed: String = Sha256::digest(xml)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if *h != signed {
            return Err(fail(
                label,
                "document hash",
                format!("printed {h}, sha256 of the signed bytes {signed}"),
            ));
        }
    }
    let mac_id = first(els, "MAC")
        .and_then(|m| m.get("ID"))
        .map(str::to_string);
    match (&stamp.number, mac_id) {
        (DocNumber::Offline(n), Some(id)) if *n == id => Ok(()),
        (DocNumber::Online(n), None) if !n.trim().is_empty() => Ok(()),
        (number, id) => Err(fail(
            label,
            "document number",
            format!("printed {number:?}, signed <MAC ID> {id:?}"),
        )),
    }
}

// ── sale / return ───────────────────────────────────────────────────────────

fn check_receipt(
    label: &str,
    is_return: bool,
    r: &Receipt,
    els: &[El],
    letters: &BTreeMap<i64, String>,
) -> Result<(), Divergence> {
    let c_t = first(els, "C").and_then(|c| c.get("T")).unwrap_or_default();
    if c_t != if is_return { "1" } else { "0" } {
        return Err(fail(
            label,
            "receipt kind",
            format!(
                "printed as a {}, signed <C T=\"{c_t}\">",
                if is_return { "return" } else { "sale" }
            ),
        ));
    }
    let e_sm = first(els, "E")
        .map(|e| e.int0("SM"))
        .transpose()?
        .ok_or_else(|| fail(label, "total", "no signed <E>".into()))?;
    if r.total_kop != e_sm {
        return Err(fail(
            label,
            "total",
            format!("printed {}, signed <E SM> {e_sm}", r.total_kop),
        ));
    }
    // Lines and their own adjustments (`NI` = the line's `N`; a check-level one has `TR="1"`).
    let mut adjust: BTreeMap<i64, i64> = BTreeMap::new();
    for e in els.iter().filter(|e| e.name == "D" || e.name == "S") {
        if e.get("TR") == Some("1") {
            return Err(fail(
                label,
                "lines",
                "a receipt-level adjustment is signed, yet the receipt printed".into(),
            ));
        }
        let ni = e.int0("NI")?;
        let sm = e.int0("SM")?;
        *adjust.entry(ni).or_default() += if e.name == "D" { -sm } else { sm };
    }
    let signed_lines: Vec<&El> = els.iter().filter(|e| e.name == "P").collect();
    if signed_lines.len() != r.lines.len() {
        return Err(fail(
            label,
            "lines",
            format!(
                "{} printed, {} signed <P>",
                r.lines.len(),
                signed_lines.len()
            ),
        ));
    }
    for (i, (line, p)) in r.lines.iter().zip(&signed_lines).enumerate() {
        let letters_signed: String = [p.int("TX")?, p.int("TX1")?]
            .into_iter()
            .flatten()
            .map(|tx| letter(letters, tx))
            .collect();
        let printed = (
            line.sum_kop,
            line.price_kop,
            line.qty_milli,
            line.adjust_kop,
        );
        let signed = (
            p.int0("SM")?,
            p.int0("PRC")?,
            p.int0("Q")?,
            adjust.get(&p.int0("N")?).copied().unwrap_or(0),
        );
        if printed != signed || line.tax_letters != letters_signed {
            return Err(fail(
                label,
                "lines",
                format!(
                    "line {i}: printed (sum, price, qty, adjustment) {printed:?} letters {:?}, \
                     signed {signed:?} letters {letters_signed:?}",
                    line.tax_letters
                ),
            ));
        }
    }
    let lines_total: i64 = r.lines.iter().map(|l| l.sum_kop + l.adjust_kop).sum();
    if lines_total != r.total_kop {
        return Err(fail(
            label,
            "lines = total",
            format!(
                "the printed lines and adjustments add up to {lines_total}, the printed total is {}",
                r.total_kop
            ),
        ));
    }
    // Payment legs, in order.
    let legs: Vec<&El> = els.iter().filter(|e| e.name == "M").collect();
    let printed_legs: Vec<(String, String, i64)> = r
        .payments
        .iter()
        .map(|p| (format!("{:?}", p.class), p.form_name.clone(), p.sum_kop))
        .collect();
    let mut signed_legs = Vec::with_capacity(legs.len());
    let mut change = 0i64;
    for m in &legs {
        signed_legs.push((
            format!("{:?}", class_of(m.get("T").unwrap_or_default())),
            m.get("NM").unwrap_or_default().to_string(),
            m.int0("SM")?,
        ));
        change += m.int0("RM")?;
    }
    if printed_legs != signed_legs {
        return Err(fail(
            label,
            "payment legs",
            format!("printed {printed_legs:?}, signed <M> {signed_legs:?}"),
        ));
    }
    let signed_change = (change > 0).then_some(change);
    if r.change_kop != signed_change {
        return Err(fail(
            label,
            "change",
            format!(
                "printed {:?}, signed Σ <M RM> {signed_change:?}",
                r.change_kop
            ),
        ));
    }
    // Tax rows: per <TX>, a VAT row and — DTPR not zero — a levy row.
    let (mut vat, mut levy) = (Vec::new(), Vec::new());
    for t in els.iter().filter(|e| e.name == "TX") {
        let tx = t.int0("TX")?;
        let l = letter(letters, tx);
        let txpr = t.get("TXPR").unwrap_or_default();
        vat.push((
            "ПДВ".to_string(),
            l.clone(),
            format!("{:?}", vat_rate(tx, txpr)),
            None,
            t.int0("TXSM")?,
        ));
        let dtpr = t.get("DTPR").unwrap_or_default();
        if !dtpr.trim().is_empty() && !rate_is_zero(dtpr) {
            levy.push((
                levy_name(dtpr).to_string(),
                l,
                format!("{:?}", TaxRate::Percent(dtpr.to_string())),
                None,
                t.int0("DTSM")?,
            ));
        }
    }
    vat.sort();
    levy.sort();
    let (p_vat, p_levy) = printed_rows(&r.taxes, false);
    if p_vat != vat {
        return Err(fail(
            label,
            "VAT rows",
            format!("printed {p_vat:?}, signed <TX> {vat:?}"),
        ));
    }
    if p_levy != levy {
        return Err(fail(
            label,
            "excise rows",
            format!("printed {p_levy:?}, signed <TX> {levy:?}"),
        ));
    }
    Ok(())
}

// ── reports ─────────────────────────────────────────────────────────────────

/// One `<TXS>` row: `txpr` / `dtpr` / `txal` / `txty` are `None` in the short form.
#[derive(Debug, Clone, Default)]
struct SignedTxs {
    tx: i64,
    txpr: Option<String>,
    dtpr: Option<String>,
    txal: Option<String>,
    txty: Option<String>,
    /// `[SMI, SMO]`, `[TXI, TXO]`, `[DTI, DTO]` (absent = 0).
    sm: [i64; 2],
    tax: [i64; 2],
    excise: [i64; 2],
}

/// What a signed Z (or the Z an X is held against) states.
#[derive(Debug, Clone, Default)]
pub struct SignedReport {
    /// `(T, NM)` → `[SMI, SMO]`, in signed order.
    forms: Vec<((String, String), [i64; 2])>,
    /// Σ `<M SMIP>` − `<M SMIM>`, Σ `<M SMOP>` − `<M SMOM>`: the cash rounding inside `forms`.
    rounding: [i64; 2],
    taxes: Vec<SignedTxs>,
    /// `<NC NI NO>`.
    counts: Option<[u64; 2]>,
    /// Σ `<IO SMI>`, Σ `<IO SMO>`.
    service: [i64; 2],
    /// `<EPZ EPC EPSM>`.
    advances: Option<(u64, i64)>,
}

fn signed_report(els: &[El]) -> Result<SignedReport, Divergence> {
    let mut s = SignedReport::default();
    for e in els {
        match e.name.as_str() {
            "M" => {
                s.rounding[0] += e.int0("SMIP")? - e.int0("SMIM")?;
                s.rounding[1] += e.int0("SMOP")? - e.int0("SMOM")?;
                s.forms.push((
                    (
                        e.get("T").unwrap_or_default().to_string(),
                        e.get("NM").unwrap_or_default().to_string(),
                    ),
                    [e.int0("SMI")?, e.int0("SMO")?],
                ));
            }
            "TXS" => s.taxes.push(SignedTxs {
                tx: e.int0("TX")?,
                txpr: e.get("TXPR").map(str::to_string),
                dtpr: e.get("DTPR").map(str::to_string),
                txal: e.get("TXAL").map(str::to_string),
                txty: e.get("TXTY").map(str::to_string),
                sm: [e.int0("SMI")?, e.int0("SMO")?],
                tax: [e.int0("TXI")?, e.int0("TXO")?],
                excise: [e.int0("DTI")?, e.int0("DTO")?],
            }),
            "IO" => {
                s.service[0] += e.int0("SMI")?;
                s.service[1] += e.int0("SMO")?;
            }
            "NC" => {
                let n = |k: &str| -> Result<u64, Divergence> {
                    u64::try_from(e.int0(k)?)
                        .map_err(|_| Divergence(format!("print oracle: negative <NC {k}>")))
                };
                s.counts = Some([n("NI")?, n("NO")?]);
            }
            "EPZ" => {
                let count = u64::try_from(e.int0("EPC")?)
                    .map_err(|_| Divergence("print oracle: negative <EPZ EPC>".into()))?;
                s.advances = Some((count, e.int0("EPSM")?));
            }
            _ => {}
        }
    }
    Ok(s)
}

/// No signed number of direction `d` is non-zero (the receipt count included, when signed).
fn direction_is_zero(s: &SignedReport, d: usize) -> bool {
    s.counts.is_none_or(|c| c[d] == 0)
        && s.forms.iter().all(|(_, sums)| sums[d] == 0)
        && s.taxes
            .iter()
            .all(|t| t.sm[d] == 0 && t.tax[d] == 0 && t.excise[d] == 0)
}

/// One printed direction against the signed one (`d`: 0 sales, 1 returns). `with_count`: the
/// form prints the receipt count (Z / X), else none (period).
fn check_section(
    label: &str,
    d: usize,
    sec: &ReportSection,
    s: &SignedReport,
    with_count: bool,
    letters: &BTreeMap<i64, String>,
) -> Result<(), Divergence> {
    let dir = if d == 0 { "sales" } else { "returns" };
    let want_count = if with_count {
        s.counts.map(|c| c[d])
    } else {
        None
    };
    if sec.receipt_count != want_count {
        return Err(fail(
            label,
            "receipt count",
            format!(
                "{dir}: printed {:?}, signed <NC> {want_count:?}",
                sec.receipt_count
            ),
        ));
    }
    let mut forms: Vec<(String, String, i64)> = s
        .forms
        .iter()
        .filter(|(_, sums)| sums[d] != 0)
        .map(|((t, nm), sums)| (format!("{:?}", class_of(t)), nm.clone(), sums[d]))
        .collect();
    forms.sort();
    let mut printed: Vec<(String, String, i64)> = sec
        .payments
        .iter()
        .map(|p| (format!("{:?}", p.class), p.form_name.clone(), p.sum_kop))
        .collect();
    printed.sort();
    if printed != forms {
        return Err(fail(
            label,
            "payment forms",
            format!("{dir}: printed {printed:?}, signed <M> {forms:?}"),
        ));
    }
    let total: i64 = s.forms.iter().map(|(_, sums)| sums[d]).sum();
    if sec.total_kop != total {
        return Err(fail(
            label,
            "total ОБІГ / ЗАГ. СУМА",
            format!("{dir}: printed {}, signed Σ <M> {total}", sec.total_kop),
        ));
    }
    let (mut vat, mut levy) = (Vec::new(), Vec::new());
    let mut tax_total = 0i64;
    let mut without_vat = total - s.rounding[d];
    for t in &s.taxes {
        tax_total += t.tax[d] + t.excise[d];
        let zero = |rate: &Option<String>| rate.as_deref().is_none_or(rate_is_zero);
        let excise_only = zero(&t.txpr) && !zero(&t.dtpr);
        if ![8, 9, 10].contains(&t.tx) && !excise_only {
            without_vat -= t.sm[d];
        }
        if t.sm[d] == 0 && t.tax[d] == 0 {
            continue;
        }
        let l = letter(letters, t.tx);
        vat.push((
            "ПДВ".to_string(),
            l.clone(),
            format!(
                "{:?}",
                vat_rate(t.tx, t.txpr.as_deref().unwrap_or_default())
            ),
            Some(t.sm[d]),
            t.tax[d],
        ));
        if t.excise[d] != 0 {
            let dtpr = t.dtpr.clone().unwrap_or_default();
            levy.push((
                levy_name(&dtpr).to_string(),
                l,
                format!("{:?}", TaxRate::Percent(dtpr)),
                Some(t.sm[d]),
                t.excise[d],
            ));
        }
    }
    vat.sort();
    levy.sort();
    let (p_vat, p_levy) = printed_rows(&sec.taxes, true);
    if p_vat != vat {
        return Err(fail(
            label,
            "turnover / VAT rows",
            format!("{dir}: printed {p_vat:?}, signed <TXS> {vat:?}"),
        ));
    }
    if p_levy != levy {
        return Err(fail(
            label,
            "excise rows",
            format!("{dir}: printed {p_levy:?}, signed <TXS> DTI/DTO {levy:?}"),
        ));
    }
    if sec.tax_total_kop != tax_total {
        return Err(fail(
            label,
            "ПОДАТОК",
            format!(
                "{dir}: printed {}, signed Σ <TXS> TX{} + DT{} = {tax_total}",
                sec.tax_total_kop,
                if d == 0 { "I" } else { "O" },
                if d == 0 { "I" } else { "O" },
            ),
        ));
    }
    if sec.not_subject_to_vat_kop != without_vat.max(0) {
        return Err(fail(
            label,
            "НЕ ОБКЛАДАЄТЬСЯ ПДВ",
            format!(
                "{dir}: printed {}, signed goods' total less the <TXS> with VAT = {without_vat}",
                sec.not_subject_to_vat_kop
            ),
        ));
    }
    Ok(())
}

fn check_returns(
    label: &str,
    returns: Option<&ReportSection>,
    s: &SignedReport,
    with_count: bool,
    letters: &BTreeMap<i64, String>,
) -> Result<(), Divergence> {
    match returns {
        Some(sec) => check_section(label, 1, sec, s, with_count, letters),
        None if direction_is_zero(s, 1) => Ok(()),
        None => Err(fail(
            label,
            "returns section",
            format!("no returns printed, yet the signed returns are not zero: {s:?}"),
        )),
    }
}

fn check_shift_report(
    label: &str,
    r: &ShiftReport,
    s: &SignedReport,
    letters: &BTreeMap<i64, String>,
) -> Result<(), Divergence> {
    check_section(label, 0, &r.sales, s, true, letters)?;
    check_returns(label, r.returns.as_ref(), s, true, letters)?;
    if [r.service_in_kop, r.service_out_kop] != s.service {
        return Err(fail(
            label,
            "service cash",
            format!(
                "printed in/out {}/{}, signed Σ <IO> {:?}",
                r.service_in_kop, r.service_out_kop, s.service
            ),
        ));
    }
    let printed = r.advances.map(|a| (a.count, a.sum_kop));
    if printed != s.advances {
        return Err(fail(
            label,
            "cash advances",
            format!("printed {printed:?}, signed <EPZ> {:?}", s.advances),
        ));
    }
    Ok(())
}

/// A printed Z, for the period check.
#[derive(Debug, Clone)]
pub struct PrintedZ {
    z_number: u64,
    ts: String,
    signed: SignedReport,
}

fn check_period(
    label: &str,
    p: &PrintPeriodReport,
    zs: &[PrintedZ],
    letters: &BTreeMap<i64, String>,
) -> Result<(), Divergence> {
    if p.z_count != zs.len() as u64 {
        return Err(fail(
            label,
            "period: Z count",
            format!("printed {}, {} Z printed on their own", p.z_count, zs.len()),
        ));
    }
    for (end, zref, z) in [
        ("first", &p.first, zs.first()),
        ("last", &p.last, zs.last()),
    ] {
        let Some(z) = z else {
            return Err(fail(
                label,
                "period: Z range",
                "a period with no Z printed".into(),
            ));
        };
        let date = format!(
            "{:04}{:02}{:02}",
            zref.date.year, zref.date.month, zref.date.day
        );
        if zref.z_number != z.z_number || !z.ts.starts_with(&date) {
            return Err(fail(
                label,
                "period: Z range",
                format!(
                    "{end} Z printed #{} on {date}, signed <Z NO> {} <TS> {}",
                    zref.z_number, z.z_number, z.ts
                ),
            ));
        }
    }
    // Every Z, summed: forms by (T, NM), tax rows by group and rates.
    let mut forms: BTreeMap<(String, String), [i64; 2]> = BTreeMap::new();
    type Key = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let mut taxes: BTreeMap<Key, SignedTxs> = BTreeMap::new();
    let mut counts = [0u64; 2];
    let mut rounding = [0i64; 2];
    let mut advances: Option<(u64, i64)> = None;
    for z in zs {
        for (sum, r) in rounding.iter_mut().zip(z.signed.rounding) {
            *sum += r;
        }
        for (key, sums) in &z.signed.forms {
            let e = forms.entry(key.clone()).or_default();
            e[0] += sums[0];
            e[1] += sums[1];
        }
        for t in &z.signed.taxes {
            let key = (
                t.tx,
                t.txpr.clone(),
                t.dtpr.clone(),
                t.txal.clone(),
                t.txty.clone(),
            );
            let e = taxes.entry(key).or_insert_with(|| SignedTxs {
                tx: t.tx,
                txpr: t.txpr.clone(),
                dtpr: t.dtpr.clone(),
                txal: t.txal.clone(),
                txty: t.txty.clone(),
                ..SignedTxs::default()
            });
            for d in 0..2 {
                e.sm[d] += t.sm[d];
                e.tax[d] += t.tax[d];
                e.excise[d] += t.excise[d];
            }
        }
        if let Some(c) = z.signed.counts {
            counts[0] += c[0];
            counts[1] += c[1];
        }
        if let Some((n, sum)) = z.signed.advances {
            let a = advances.get_or_insert((0, 0));
            a.0 += n;
            a.1 += sum;
        }
    }
    let summed = SignedReport {
        forms: forms.into_iter().collect(),
        rounding,
        taxes: taxes.into_values().collect(),
        counts: Some(counts),
        service: [0, 0],
        advances,
    };
    check_section(label, 0, &p.sales, &summed, false, letters)?;
    check_returns(label, p.returns.as_ref(), &summed, false, letters)?;
    let printed = p.advances.map(|a| (a.count, a.sum_kop));
    if printed != summed.advances {
        return Err(fail(
            label,
            "period: cash advances",
            format!("printed {printed:?}, signed Σ <EPZ> {:?}", summed.advances),
        ));
    }
    Ok(())
}

// ── one stored document ─────────────────────────────────────────────────────

/// The identities of one printed document against its own signed bytes. Returns the Z's signed
/// report for the period check.
fn check_document(
    label: &str,
    doc_type: &str,
    doc: &Document,
    xml: &[u8],
    letters: &BTreeMap<i64, String>,
) -> Result<Option<PrintedZ>, Divergence> {
    let els = decode(label, xml)?;
    let kind_mismatch = || {
        fail(
            label,
            "document kind",
            format!("a {doc_type} printed as {doc:?}"),
        )
    };
    match (doc_type, doc) {
        ("SELL", Document::Sale { stamp, receipt })
        | ("RETURN", Document::Return { stamp, receipt }) => {
            check_stamp(label, stamp, &els, xml)?;
            check_receipt(label, doc_type == "RETURN", receipt, &els, letters)?;
            Ok(None)
        }
        ("SERVICE_IN", Document::ServiceIn { stamp, amount_kop })
        | ("SERVICE_OUT", Document::ServiceOut { stamp, amount_kop }) => {
            check_stamp(label, stamp, &els, xml)?;
            let tag = if doc_type == "SERVICE_IN" { "I" } else { "O" };
            let signed = first(&els, tag).map(|e| e.int0("SM")).transpose()?;
            if signed != Some(*amount_kop) {
                return Err(fail(
                    label,
                    "service cash amount",
                    format!("printed {amount_kop}, signed <{tag} SM> {signed:?}"),
                ));
            }
            Ok(None)
        }
        ("CASH_ADVANCE_EPZ", Document::CashAdvance { stamp, advance }) => {
            check_stamp(label, stamp, &els, xml)?;
            let signed = first(&els, "E").map(|e| e.int0("SM")).transpose()?;
            if signed != Some(advance.sum_kop) {
                return Err(fail(
                    label,
                    "cash advance amount",
                    format!("printed {}, signed <E SM> {signed:?}", advance.sum_kop),
                ));
            }
            Ok(None)
        }
        (
            "Z_REPORT",
            Document::ZReport {
                stamp,
                z_number,
                report,
            },
        ) => {
            check_stamp(label, stamp, &els, xml)?;
            let signed_no = first(&els, "Z").map(|z| z.int("NO")).transpose()?.flatten();
            if signed_no != Some(*z_number as i64) {
                return Err(fail(
                    label,
                    "Z number",
                    format!("printed #{z_number}, signed <Z NO> {signed_no:?}"),
                ));
            }
            let signed = signed_report(&els)?;
            check_shift_report(label, report, &signed, letters)?;
            let ts = first(&els, "TS")
                .map(|e| e.text.trim().to_string())
                .unwrap_or_default();
            Ok(Some(PrintedZ {
                z_number: *z_number,
                ts,
                signed,
            }))
        }
        ("SHIFT_OPEN", Document::ShiftOpen { stamp })
        | ("OFFLINE_SESSION_BEGIN", Document::OfflineBegin { stamp })
        | ("OFFLINE_SESSION_END", Document::OfflineEnd { stamp }) => {
            check_stamp(label, stamp, &els, xml)?;
            Ok(None)
        }
        _ => Err(kind_mismatch()),
    }
}

// ── the ledger side ─────────────────────────────────────────────────────────

/// The register's tax letters by group number, as its tax table holds them.
async fn letters(
    secure: &SqlitePool,
    fiscal_number: &str,
) -> Result<BTreeMap<i64, String>, Divergence> {
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT tx_num, letter FROM tax_groups WHERE fn = ?")
            .bind(fiscal_number)
            .fetch_all(secure)
            .await
            .map_err(|e| Divergence(format!("print oracle: tax table read failed: {e}")))?;
    Ok(rows
        .into_iter()
        .map(|(tx, l)| (tx, l.trim().to_string()))
        .collect())
}

/// `(document_id, lnd, doc_type, state, PAYLOAD_XML)`.
type DocRow = (Vec<u8>, i64, String, String, Option<Vec<u8>>);

/// Print every document of `fiscal_number` at `lnd >= lnd_from` through the reprint route's
/// builder and hold it against its signed bytes. Returns the Z reports that printed, in `lnd`
/// order.
pub async fn check_documents(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    lnd_from: i64,
) -> Result<Vec<PrintedZ>, Divergence> {
    let rows: Vec<DocRow> = sqlx::query_as(
        "SELECT fd.document_id, fd.lnd, fd.doc_type, fd.state, df.content \
         FROM fiscal_documents fd \
         LEFT JOIN document_files df \
           ON df.document_id = fd.document_id AND df.kind = 'PAYLOAD_XML' \
         WHERE fd.fiscal_number = ? AND fd.lnd >= ? \
         ORDER BY fd.lnd",
    )
    .bind(fiscal_number)
    .bind(lnd_from)
    .fetch_all(main)
    .await
    .map_err(|e| Divergence(format!("print oracle: document read failed: {e}")))?;
    let letters = letters(secure, fiscal_number).await?;
    let mut zs = Vec::new();
    for (id, lnd, doc_type, state, xml) in rows {
        if !PRINTABLE_KINDS.contains(&doc_type.as_str()) {
            continue;
        }
        let label = format!("fn {fiscal_number} lnd {lnd} {doc_type} [{state}]");
        let id: [u8; 16] = id
            .as_slice()
            .try_into()
            .map_err(|_| Divergence(format!("print oracle: {label} — a {}-byte id", id.len())))?;
        let source = PrintSource::Stored(Selector::Id(id));
        let viewed = printable::view(main, secure, fiscal_number, &source, Utc::now()).await;
        let (doc, rp) = match viewed {
            Ok(v) => v,
            // Never a receipt: any refusal is right.
            Err(_) if NEVER_PRINT.contains(&state.as_str()) => continue,
            // Mid-drain (`SENDING` / `ERROR_RETRYABLE`): an online document is not issued yet.
            Err(PrintBlockError::View(PrintViewError::NotPrintable(NotPrintable::NotIssued {
                ..
            }))) if !MUST_PRINT.contains(&state.as_str()) => continue,
            Err(e) => {
                return Err(fail(
                    &label,
                    "issued but refused",
                    format!("production refuses to print an issued {doc_type}: {e}"),
                ))
            }
        };
        if NEVER_PRINT.contains(&state.as_str()) {
            return Err(fail(
                &label,
                "printed but not issued",
                format!("a {state} document is never a receipt, yet it printed"),
            ));
        }
        printable::block(&doc, &rp, rp.settings.width()).map_err(|e| {
            fail(
                &label,
                "layout refused",
                format!("the layout refuses a printable view: {e}"),
            )
        })?;
        let xml = xml.ok_or_else(|| {
            fail(
                &label,
                "no signed bytes",
                "the document printed, yet no PAYLOAD_XML is held".into(),
            )
        })?;
        if let Some(z) = check_document(&label, &doc_type, &doc, &xml, &letters)? {
            zs.push(z);
        }
    }
    Ok(zs)
}

/// Is the register's shift open, as the X answer reads it (`node_state.shift_state` not
/// `CREATED` / `CLOSED` / `REQUIRES_MANUAL_RECONCILIATION` / `ERROR`, a current shift named)?
async fn shift_open(main: &SqlitePool, fiscal_number: &str) -> Result<bool, Divergence> {
    let row: Option<(String, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT shift_state, current_shift_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(main)
    .await
    .map_err(|e| Divergence(format!("print oracle: node_state read failed: {e}")))?;
    Ok(matches!(
        row,
        Some((state, Some(_)))
            if !matches!(
                state.as_str(),
                "CREATED" | "CLOSED" | "REQUIRES_MANUAL_RECONCILIATION" | "ERROR"
            )
    ))
}

/// The X report of the open shift against the Z the signer would build from the same body.
pub async fn check_x_report(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
) -> Result<(), Divergence> {
    let label = format!("fn {fiscal_number} X report");
    let open = shift_open(main, fiscal_number).await?;
    let viewed = printable::view(
        main,
        secure,
        fiscal_number,
        &PrintSource::XReport,
        Utc::now(),
    )
    .await;
    let (doc, rp) = match viewed {
        Ok(v) => v,
        Err(_) if !open => return Ok(()),
        Err(e) => {
            return Err(fail(
                &label,
                "issued but refused",
                format!("the shift is open, yet production refuses its X: {e}"),
            ))
        }
    };
    printable::block(&doc, &rp, rp.settings.width())
        .map_err(|e| fail(&label, "layout refused", format!("{e}")))?;
    let Document::XReport { report, .. } = &doc else {
        return Err(fail(
            &label,
            "document kind",
            format!("an X printed as {doc:?}"),
        ));
    };
    let body = prro::runtime::ingress::convert::aggregate_z_payload(main, fiscal_number)
        .await
        .map_err(|e| {
            fail(
                &label,
                "the Z body",
                format!("cannot aggregate the shift: {e}"),
            )
        })?;
    let xml = prro::services::write_path::stage_sign::z_report_xml_from_json_for_testing(
        prro::xml::DocumentHeader::with_defaults(
            fiscal_number,
            "12345678",
            1,
            "20260101000000",
            "",
        ),
        1,
        &body.payload_json,
    )
    .map_err(|e| {
        fail(
            &label,
            "the Z body",
            format!("the signer cannot build the Z: {e}"),
        )
    })?;
    let signed = signed_report(&decode(&label, &xml)?)?;
    check_shift_report(
        &label,
        report,
        &signed,
        &letters(secure, fiscal_number).await?,
    )
}

/// The period report over every day against the Z reports that printed (`zs`, `lnd` order).
pub async fn check_period_report(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    zs: &[PrintedZ],
) -> Result<(), Divergence> {
    let label = format!("fn {fiscal_number} period report");
    let (from, to) = (
        NaiveDate::from_ymd_opt(2000, 1, 1).expect("a date"),
        NaiveDate::from_ymd_opt(2100, 12, 31).expect("a date"),
    );
    let viewed = printable::view(
        main,
        secure,
        fiscal_number,
        &PrintSource::Period { from, to },
        Utc::now(),
    )
    .await;
    match viewed {
        Err(PrintBlockError::View(PrintViewError::NotFound(Missing::ZReportsInPeriod)))
            if zs.is_empty() =>
        {
            Ok(())
        }
        Err(e) => Err(fail(
            &label,
            "issued but refused",
            format!(
                "{} Z printed, yet the period report is refused: {e}",
                zs.len()
            ),
        )),
        Ok((doc, rp)) => {
            printable::block(&doc, &rp, rp.settings.width())
                .map_err(|e| fail(&label, "layout refused", format!("{e}")))?;
            let Document::PeriodReport { report, .. } = &doc else {
                return Err(fail(
                    &label,
                    "document kind",
                    format!("a period printed as {doc:?}"),
                ));
            };
            check_period(&label, report, zs, &letters(secure, fiscal_number).await?)
        }
    }
}

/// After one step: the documents the step minted (`lnd >= lnd_from`) and the X of the open shift.
pub async fn check_after_step(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    lnd_from: i64,
) -> Result<(), Divergence> {
    check_documents(main, secure, fiscal_number, lnd_from).await?;
    check_x_report(main, secure, fiscal_number).await
}

/// At the terminal: every document of the register, the X of the open shift, the period report.
pub async fn check_all(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
) -> Result<(), Divergence> {
    let zs = check_documents(main, secure, fiscal_number, i64::MIN).await?;
    check_x_report(main, secure, fiscal_number).await?;
    check_period_report(main, secure, fiscal_number, &zs).await
}

// ── the oracle's own teeth (pure) ───────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use prro_print::{ReportPayment, TaxLine};

    fn letters() -> BTreeMap<i64, String> {
        [(5, "ГБ"), (9, "Ж")]
            .into_iter()
            .map(|(tx, l)| (tx, l.to_string()))
            .collect()
    }

    /// The rehearsal's Z: «ГБ» sold for 150.00 (excise 7.14) and returned for 150.00, «Ж» sold for
    /// 50.00; one cash form.
    const Z: &str = "<Z NO=\"3\"><TXS DTI=\"714\" DTO=\"714\" DTPR=\"5.00\" SMI=\"15000\" \
        SMO=\"15000\" TS=\"\" TX=\"5\" TXAL=\"2\" TXI=\"0\" TXO=\"0\" TXPR=\"0.00\" TXTY=\"0\"></TXS>\
        <TXS DTPR=\"0.00\" SMI=\"5000\" SMO=\"0\" TS=\"\" TX=\"9\" TXAL=\"0\" TXI=\"0\" TXO=\"0\" \
        TXPR=\"0.00\" TXTY=\"0\"></TXS><M NM=\"Cash\" SMI=\"20000\" SMO=\"15000\" T=\"0\"></M>\
        <NC NI=\"2\" NO=\"1\"></NC></Z>";

    fn row(kind: TaxKind, letter: &str, rate: TaxRate, turnover: i64, tax: i64) -> TaxLine {
        TaxLine {
            kind,
            letter: letter.into(),
            rate,
            turnover_kop: turnover,
            tax_kop: tax,
        }
    }

    fn levy() -> TaxKind {
        TaxKind::Levy {
            name: "АКЦ.ПОД.".into(),
        }
    }

    fn section(count: u64, cash: i64, taxes: Vec<TaxLine>, tax_total: i64) -> ReportSection {
        ReportSection {
            receipt_count: Some(count),
            payments: vec![ReportPayment {
                class: PayClass::Cash,
                form_name: "Cash".into(),
                sum_kop: cash,
            }],
            taxes,
            total_kop: cash,
            // «ГБ» is excise only, «Ж» without VAT: nothing in this Z is subject to VAT.
            not_subject_to_vat_kop: cash,
            tax_total_kop: tax_total,
            rounding_down_kop: None,
            rounding_up_kop: None,
        }
    }

    /// The Z printed right: the excise row of «ГБ» in both directions, `ПОДАТОК` = 7.14.
    fn printed_right() -> ShiftReport {
        let pct = |r: &str| TaxRate::Percent(r.into());
        ShiftReport {
            sales: section(
                2,
                20000,
                vec![
                    row(TaxKind::Vat, "ГБ", pct("0.00"), 15000, 0),
                    row(TaxKind::Vat, "Ж", TaxRate::WithoutVat, 5000, 0),
                    row(levy(), "ГБ", pct("5.00"), 15000, 714),
                ],
                714,
            ),
            returns: Some(section(
                1,
                15000,
                vec![
                    row(TaxKind::Vat, "ГБ", pct("0.00"), 15000, 0),
                    row(levy(), "ГБ", pct("5.00"), 15000, 714),
                ],
                714,
            )),
            service_in_kop: 0,
            service_out_kop: 0,
            cash_in_safe_kop: None,
            advances: None,
        }
    }

    fn verdict(r: &ShiftReport) -> Result<(), Divergence> {
        let signed = signed_report(&elements(Z)).expect("the Z reads");
        check_shift_report("teeth", r, &signed, &letters())
    }

    fn family(r: &ShiftReport) -> String {
        verdict(r).expect_err("the oracle must refuse this print").0
    }

    #[test]
    fn print_oracle_accepts_a_z_printed_as_signed() {
        verdict(&printed_right()).expect("the right print passes");
    }

    /// The 2026-12-15 defect, as the print oracle sees it: no excise row, `ПОДАТОК 0.00`.
    #[test]
    fn print_oracle_refuses_the_rehearsal_defect() {
        let mut r = printed_right();
        r.sales.taxes.retain(|t| t.kind == TaxKind::Vat);
        r.sales.tax_total_kop = 0;
        assert!(family(&r).contains("(excise rows)"), "{}", family(&r));
        let mut r = printed_right();
        r.sales.tax_total_kop = 0;
        assert!(family(&r).contains("(ПОДАТОК)"), "{}", family(&r));
    }

    #[test]
    fn print_oracle_refuses_each_wrong_number() {
        type Mutate = Box<dyn Fn(&mut ShiftReport)>;
        let cases: Vec<(&str, Mutate)> = vec![
            (
                "(payment forms)",
                Box::new(|r: &mut ShiftReport| r.sales.payments[0].sum_kop += 1),
            ),
            (
                "(total ОБІГ / ЗАГ. СУМА)",
                Box::new(|r: &mut ShiftReport| r.sales.total_kop += 1),
            ),
            (
                "(turnover / VAT rows)",
                Box::new(|r: &mut ShiftReport| r.sales.taxes[0].turnover_kop += 1),
            ),
            (
                "(excise rows)",
                Box::new(|r: &mut ShiftReport| r.sales.taxes[2].tax_kop += 1),
            ),
            (
                "(receipt count)",
                Box::new(|r: &mut ShiftReport| r.sales.receipt_count = Some(3)),
            ),
            (
                "(НЕ ОБКЛАДАЄТЬСЯ ПДВ)",
                Box::new(|r: &mut ShiftReport| r.sales.not_subject_to_vat_kop -= 1),
            ),
            (
                "(returns section)",
                Box::new(|r: &mut ShiftReport| r.returns = None),
            ),
            (
                "(service cash)",
                Box::new(|r: &mut ShiftReport| r.service_in_kop = 1),
            ),
        ];
        for (want, mutate) in cases {
            let mut r = printed_right();
            mutate(&mut r);
            let got = family(&r);
            assert!(got.contains(want), "{want}: {got}");
        }
    }

    /// The turnover not subject to VAT of a signed Z with VAT goods, VAT with an excise, and a
    /// cash rounding: only the group without VAT, the rounding in neither direction.
    #[test]
    fn print_oracle_takes_the_vat_groups_and_the_rounding_out_of_the_untaxed_turnover() {
        let z = "<Z NO=\"4\"><TXS DTI=\"48\" DTPR=\"5.00\" SMI=\"1208\" SMO=\"0\" TX=\"5\" \
            TXI=\"193\" TXO=\"0\" TXPR=\"20.00\"></TXS><TXS DTPR=\"0.00\" SMI=\"300\" SMO=\"0\" \
            TX=\"9\" TXI=\"0\" TXO=\"0\" TXPR=\"0.00\"></TXS><M NM=\"Cash\" SMI=\"1510\" \
            SMIM=\"3\" SMIP=\"5\" SMO=\"0\" T=\"0\"></M><NC NI=\"2\" NO=\"0\"></NC></Z>";
        let signed = signed_report(&elements(z)).expect("the Z reads");
        let pct = |r: &str| TaxRate::Percent(r.into());
        let mut sales = section(
            2,
            1510,
            vec![
                row(TaxKind::Vat, "ГБ", pct("20.00"), 1208, 193),
                row(TaxKind::Vat, "Ж", TaxRate::WithoutVat, 300, 0),
                row(levy(), "ГБ", pct("5.00"), 1208, 48),
            ],
            241,
        );
        for (printed, right) in [(300, true), (302, false), (1508, false)] {
            sales.not_subject_to_vat_kop = printed;
            let verdict = check_section("teeth", 0, &sales, &signed, true, &letters());
            assert_eq!(verdict.is_ok(), right, "{printed}: {verdict:?}");
        }
    }

    #[test]
    fn print_oracle_reads_both_quote_styles_and_text() {
        let els = elements("<DAT><TS>20261215101500</TS></DAT><MAC ID='DRILL-1'>ab</MAC>");
        assert_eq!(first(&els, "TS").unwrap().text, "20261215101500");
        let mac = first(&els, "MAC").unwrap();
        assert_eq!((mac.get("ID"), mac.text.as_str()), (Some("DRILL-1"), "ab"));
    }
}
