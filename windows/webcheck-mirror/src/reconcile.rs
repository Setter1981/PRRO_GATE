//! `reconcile` — a day's shifts of one register: WebCheck's Z report beside the gateway's, line
//! by line, every difference counted, the differences known to be harmless listed apart.
//!
//! **WebCheck's side comes from the recording, and only from it.** WebCheck builds its Z
//! (`StringXML.cs`, `ReportXZ`: `<DAT><Z NO><TXS…/><M…/><NC…/><IO…/><EPZ…/></Z></DAT>`, sums in
//! hryvnias with two decimals, `All.Bablo`), keeps it after an accepted `ReportZ`
//! (`ClassFiscal.cs:680`, `All.A.Report`) and hands it out ONCE: as the answer of the next
//! `StatusBarXML()` (`ClassFiscal.cs:1407-1416`). The tee records that answer, so WebCheck's Z is
//! the `ret` of the first `StatusBarXML` the same 1C process makes after the accepted `ReportZ`.
//! Through the add-in (`AddIn.vk_WebCheck`) 1C is given only the number of receipts and the Z's
//! number (`vk_WebCheck.cs:738`): such a shift is reported as not compared, never guessed.
//!
//! **The gateway's side comes over its read-only HTTP.** The mirror's journal names the
//! gateway's Z of each recorded `ReportZ` (the `fiscal_id` of its `Z_REPORT` step); the reprint
//! route `GET /v1/print/<fn>?number=<it>` answers with `z_report`: that Z's own XML (the same
//! vocabulary, sums in kopecks), the closing drawer of its shift and the mode the shift was
//! opened in.
//!
//! **Privacy.** The report holds numbers, times, tax-group letters and payment-form names only
//! — no goods, no cashiers, no tax numbers; the registers as the operator named them. It can be
//! forwarded.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::Value;

use crate::decimal;
use crate::spool::{self, SpoolCall, SpoolError};
use crate::translate::{add_in_equivalent, attr, clean_xml, ADD_IN_CALL};

// ── a Z report, either side ─────────────────────────────────────────────────

/// How the sums of a Z are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// WebCheck's Z: hryvnias with two decimals (`All.Bablo`).
    Hryvnias,
    /// The gateway's Z (the protocol's form): whole kopecks.
    Kopecks,
}

/// One tax group of a Z (`<TXS>`), sums in kopecks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaxRow {
    /// The letter the Z names (`N`, WebCheck only).
    pub letter: Option<String>,
    pub turnover_in: i64,
    pub turnover_out: i64,
    pub vat_in: i64,
    pub vat_out: i64,
    pub excise_in: i64,
    pub excise_out: i64,
}

impl TaxRow {
    fn is_zero(&self) -> bool {
        [
            self.turnover_in,
            self.turnover_out,
            self.vat_in,
            self.vat_out,
            self.excise_in,
            self.excise_out,
        ]
        .iter()
        .all(|v| *v == 0)
    }
}

/// One payment form of a Z (`<M>`), sums in kopecks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PayRow {
    /// `NM` as written.
    pub name: String,
    /// `T`: 0 cash, otherwise the kind of non-cash form.
    pub code: String,
    pub sum_in: i64,
    pub sum_out: i64,
}

/// What a Z report states, sums in kopecks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZFigures {
    /// `<DAT FN>` — used to check whose report it is, never printed.
    pub register: Option<String>,
    /// `<Z NO>`.
    pub z_number: Option<u64>,
    /// `<NC NI>` / `<NC NO>`.
    pub sales: u64,
    pub returns: u64,
    /// By tax-group number (`TX`; WebCheck's numbering, which the mirror sends the gateway).
    pub taxes: BTreeMap<u32, TaxRow>,
    /// In the order of the Z; two rows of one name (any case) are one form.
    pub payments: Vec<PayRow>,
    /// `<IO SMI>` / `<IO SMO>`, every row.
    pub service_in: i64,
    pub service_out: i64,
    /// `<EPZ EPC>` / `<EPZ EPSM>`: cash handed out against a card.
    pub advances_count: u64,
    pub advances_sum: i64,
}

impl ZFigures {
    /// The shift's own cash, as WebCheck counts it (`All.Nal()`, All.cs:431): the cash form's
    /// sales − its returns + service deposits − withdrawals − cash handed out against a card.
    pub fn own_cash(&self) -> i64 {
        let cash: i64 = self
            .payments
            .iter()
            .filter(|p| p.code.trim() == "0")
            .map(|p| p.sum_in - p.sum_out)
            .sum();
        cash + self.service_in - self.service_out - self.advances_sum
    }
}

/// Read a Z report. The error names what could not be read — never a value from it.
pub fn parse_z(xml: &str, unit: Unit) -> Result<ZFigures, String> {
    let cleaned = clean_xml(xml);
    let doc = roxmltree::Document::parse(&cleaned).map_err(|_| "not well-formed XML".to_owned())?;
    let named = |name: &'static str| {
        doc.descendants()
            .find(move |n| n.is_element() && n.tag_name().name() == name)
    };
    let z = named("z").ok_or_else(|| "no <Z> element".to_owned())?;
    let mut figures = ZFigures {
        register: named("dat")
            .and_then(|dat| attr(dat, "fn"))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned),
        z_number: attr(z, "no").and_then(|v| v.trim().parse().ok()),
        ..ZFigures::default()
    };
    for row in z.children().filter(roxmltree::Node::is_element) {
        let tag = row.tag_name().name();
        let sum = |name: &str| amount(row, tag, name, unit);
        match tag {
            "txs" => {
                let tx = attr(row, "tx")
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .ok_or_else(|| "<TXS> without a group number".to_owned())?;
                let entry = figures.taxes.entry(tx).or_default();
                if entry.letter.is_none() {
                    entry.letter = attr(row, "n")
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                }
                entry.turnover_in += sum("smi")?;
                entry.turnover_out += sum("smo")?;
                entry.vat_in += sum("txi")?;
                entry.vat_out += sum("txo")?;
                entry.excise_in += sum("dti")?;
                entry.excise_out += sum("dto")?;
            }
            "m" => {
                let name = attr(row, "nm").map_or("", str::trim);
                if name.is_empty() {
                    return Err("<M> without a name".to_owned());
                }
                let (sum_in, sum_out) = (sum("smi")?, sum("smo")?);
                let key = name.to_lowercase();
                match figures
                    .payments
                    .iter_mut()
                    .find(|p| p.name.to_lowercase() == key)
                {
                    Some(form) => {
                        form.sum_in += sum_in;
                        form.sum_out += sum_out;
                    }
                    None => figures.payments.push(PayRow {
                        name: name.to_owned(),
                        code: attr(row, "t").map_or("", str::trim).to_owned(),
                        sum_in,
                        sum_out,
                    }),
                }
            }
            "io" => {
                figures.service_in += sum("smi")?;
                figures.service_out += sum("smo")?;
            }
            "nc" => {
                figures.sales += count(row, "nc", "ni")?;
                figures.returns += count(row, "nc", "no")?;
            }
            "epz" => {
                figures.advances_count += count(row, "epz", "epc")?;
                figures.advances_sum += sum("epsm")?;
            }
            _ => {}
        }
    }
    Ok(figures)
}

/// A sum attribute in kopecks; absent or empty = 0. Spaces (a thousands separator) are dropped.
fn amount(node: roxmltree::Node<'_, '_>, tag: &str, name: &str, unit: Unit) -> Result<i64, String> {
    let bad = || {
        format!(
            "<{}> {}: not a sum",
            tag.to_uppercase(),
            name.to_uppercase()
        )
    };
    let text: String = attr(node, name)
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if text.is_empty() {
        return Ok(0);
    }
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.as_str()),
    };
    let magnitude = match unit {
        Unit::Hryvnias => decimal::kopecks(digits).map_err(|_| bad())?,
        Unit::Kopecks if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            digits.parse::<u64>().map_err(|_| bad())?
        }
        Unit::Kopecks => return Err(bad()),
    };
    let value = i64::try_from(magnitude).map_err(|_| bad())?;
    Ok(if negative { -value } else { value })
}

/// A count attribute; absent or empty = 0.
fn count(node: roxmltree::Node<'_, '_>, tag: &str, name: &str) -> Result<u64, String> {
    match attr(node, name).map(str::trim) {
        None | Some("") => Ok(0),
        Some(text) => text.parse().map_err(|_| {
            format!(
                "<{}> {}: not a count",
                tag.to_uppercase(),
                name.to_uppercase()
            )
        }),
    }
}

// ── WebCheck's shifts, from the recording ───────────────────────────────────

/// Why WebCheck's Z of a closed shift is not in the recording.
const NO_STATUS_READ: &str =
    "після ReportZ 1С не запитала StatusBarXML, а WebCheck віддає Z-звіт лише у відповіді на нього";
const VIA_ADD_IN: &str =
    "1С працює з WebCheck через драйвер обладнання, а драйвер Z-звіт до 1С не передає";
const NOT_A_REPORT: &str = "відповідь StatusBarXML після ReportZ — не Z-звіт цієї каси";

/// WebCheck's Z of a closed shift, as the recording holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebcheckZ {
    /// The Z XML WebCheck handed to 1C.
    Recorded(String),
    /// Not in the recording, and why.
    NotRecorded(&'static str),
}

/// The accepted `ReportZ` that closed a shift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZCall {
    /// The recorded call's identity (`ts`, `pid`, `n`) — also its key in the mirror's journal.
    pub ts: String,
    pub pid: u32,
    pub n: u64,
    pub z: WebcheckZ,
}

/// One shift of WebCheck's register, as the recording shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebcheckShift {
    /// When the accepted `OpenShift` was called; `None` when the recording starts mid-shift.
    pub opened_at: Option<String>,
    /// The accepted `ReportZ`; `None` while the shift is open.
    pub closed: Option<ZCall>,
}

/// What a 1C process's next `StatusBarXML` answer will be.
enum Pending {
    /// The Z of this shift (index).
    Z(usize),
    /// Some other report (an X, another register's Z): WebCheck replaced the Z with it.
    Other,
}

/// The shifts of `webcheck_fn` in the spool `files` (oldest first), in the order recorded.
pub fn webcheck_shifts(files: &[PathBuf], webcheck_fn: &str) -> Result<Vec<WebcheckShift>, String> {
    let mut shifts: Vec<WebcheckShift> = Vec::new();
    let mut open: Option<usize> = None;
    let mut pending: BTreeMap<u32, Pending> = BTreeMap::new();
    for file in files {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        for (index, raw) in text.lines().enumerate() {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let call = match spool::parse_line(raw) {
                Ok(call) => call,
                Err(error @ SpoolError::UnknownVersion(_)) => {
                    return Err(format!("{}:{}: {error}", file.display(), index + 1))
                }
                // A torn line hides nothing else.
                Err(SpoolError::Malformed(_)) => continue,
            };
            if call.verb == "StatusBarXML" {
                if let Some(Pending::Z(at)) = pending.remove(&call.pid) {
                    if let Some(closed) = shifts[at].closed.as_mut() {
                        closed.z = z_answer(call.ret.as_deref(), webcheck_fn);
                    }
                }
                continue;
            }
            let via_add_in = call.verb == ADD_IN_CALL;
            let call = if via_add_in {
                match add_in_equivalent(&call) {
                    Some(equivalent) => equivalent,
                    None => continue,
                }
            } else {
                call
            };
            if !matches!(call.verb.as_str(), "OpenShift" | "ReportZ" | "ReportX")
                || !call.accepted()
            {
                continue;
            }
            if parameters_fn(&call).as_deref() != Some(webcheck_fn) {
                if call.verb != "OpenShift" {
                    // Another register's report in the same WebCheck replaces a pending one.
                    pending.insert(call.pid, Pending::Other);
                }
                continue;
            }
            match call.verb.as_str() {
                "OpenShift" => {
                    if open.is_some() {
                        // WebCheck opens no shift over an open one: that one was closed by a Z
                        // the recording does not have — there is nothing to compare it by.
                        shifts.pop();
                    }
                    shifts.push(WebcheckShift {
                        opened_at: Some(call.ts.clone()),
                        closed: None,
                    });
                    open = Some(shifts.len() - 1);
                }
                "ReportZ" => {
                    let at = open.take().unwrap_or_else(|| {
                        shifts.push(WebcheckShift {
                            opened_at: None,
                            closed: None,
                        });
                        shifts.len() - 1
                    });
                    shifts[at].closed = Some(ZCall {
                        ts: call.ts.clone(),
                        pid: call.pid,
                        n: call.n,
                        z: WebcheckZ::NotRecorded(if via_add_in {
                            VIA_ADD_IN
                        } else {
                            NO_STATUS_READ
                        }),
                    });
                    if !via_add_in {
                        pending.insert(call.pid, Pending::Z(at));
                    }
                }
                _ => {
                    pending.insert(call.pid, Pending::Other);
                }
            }
        }
    }
    Ok(shifts)
}

/// The register a recorded `OpenShift` / `ReportZ` / `ReportX` names (`Parameters/@fn`).
fn parameters_fn(call: &SpoolCall) -> Option<String> {
    let xml = call.args.first()?.as_deref()?;
    let cleaned = clean_xml(xml);
    let doc = roxmltree::Document::parse(&cleaned).ok()?;
    let root = doc.root_element();
    if !root
        .tag_name()
        .name()
        .eq_ignore_ascii_case("inputparameters")
    {
        return None;
    }
    root.children()
        .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("parameters"))
        .and_then(|n| attr(n, "fn"))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// The `StatusBarXML` answer after an accepted `ReportZ`: the Z, when it is one of this register.
fn z_answer(answer: Option<&str>, webcheck_fn: &str) -> WebcheckZ {
    match answer.map(|xml| (xml, parse_z(xml, Unit::Hryvnias))) {
        Some((xml, Ok(z))) if z.register.as_deref().is_none_or(|r| r == webcheck_fn) => {
            WebcheckZ::Recorded(xml.to_owned())
        }
        // A Z of WebCheck's that cannot be read is still WebCheck's Z: recorded, and the
        // comparison says it cannot be read.
        Some((xml, Err(_))) if xml.to_ascii_lowercase().contains("<z ") => {
            WebcheckZ::Recorded(xml.to_owned())
        }
        _ => WebcheckZ::NotRecorded(NOT_A_REPORT),
    }
}

// ── the gateway's Z, by the mirror's journal ────────────────────────────────

/// What the mirror's journal says about the gateway's Z of one recorded `ReportZ`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayZRef {
    /// Issued under this number (the `Z_REPORT` step's `fiscal_id`).
    Issued(String),
    /// Not issued, and the gateway's code (or the mirror's) for why.
    NotIssued(String),
}

/// The journal's Z lines by recorded call (`ts`, `pid`, `n`); a later line of the same call (a
/// replay) wins.
pub fn journal_z_reports(journal: &str) -> BTreeMap<(String, u32, u64), GatewayZRef> {
    let mut found = BTreeMap::new();
    for raw in journal.lines() {
        let Ok(record) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let (Some(ts), Some(pid), Some(n)) = (
            record["ts"].as_str(),
            record["pid"].as_u64().and_then(|p| u32::try_from(p).ok()),
            record["n"].as_u64(),
        ) else {
            continue;
        };
        let z_step = record["steps"]
            .as_array()
            .and_then(|steps| steps.iter().find(|s| s["command_type"] == "Z_REPORT"));
        let reference = match z_step {
            Some(step) => match (step["ok"].as_bool(), step["fiscal_id"].as_str()) {
                (Some(true), Some(id)) if !id.trim().is_empty() => {
                    GatewayZRef::Issued(id.trim().to_owned())
                }
                _ => GatewayZRef::NotIssued(code_text(step["error_code"].as_str(), "відмова")),
            },
            None if record["result"] == "not_mirrored" => GatewayZRef::NotIssued(format!(
                "зеркало не надіслало: {}",
                code_text(record["code"].as_str(), "?")
            )),
            None => continue,
        };
        found.insert((ts.to_owned(), pid, n), reference);
    }
    found
}

/// A machine code from the journal, as it may be printed: `A-Z 0-9 _` only.
fn code_text(code: Option<&str>, otherwise: &str) -> String {
    let code: String = code
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(40)
        .collect();
    if code.is_empty() {
        otherwise.to_owned()
    } else {
        code
    }
}

/// The gateway's answer about one of its Z reports (`z_report` of `GET /v1/print`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewayZ {
    pub report_xml: Option<String>,
    /// The closing drawer of the Z's shift; `None` until that shift is closed.
    pub cash_in_safe_kop: Option<i64>,
    /// `CARRY` / `RESET` — how the Z's shift was opened.
    pub opening_cash_mode: Option<String>,
}

/// The gateway's read-only side, as the reconciliation sees it.
pub trait GatewayReader {
    /// The Z report of the gateway's register `gateway_fn` printed under `number`.
    fn z_report(&mut self, gateway_fn: &str, number: &str) -> Result<GatewayZ, String>;
}

/// The real gateway: `GET <base>/v1/print/<fn>?number=<number>`. Like the runner's
/// `HttpGateway`, a register may have an address of its own.
pub struct HttpReader {
    base: String,
    by_register: BTreeMap<String, String>,
    agent: ureq::Agent,
}

impl HttpReader {
    pub fn new(base: &str, timeout: std::time::Duration) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            by_register: BTreeMap::new(),
            agent: ureq::AgentBuilder::new().timeout(timeout).build(),
        }
    }

    /// Requests for `fiscal_number` (the gateway's register) go to `base` instead.
    pub fn with_register(mut self, fiscal_number: &str, base: &str) -> Self {
        self.by_register.insert(
            fiscal_number.to_owned(),
            base.trim_end_matches('/').to_owned(),
        );
        self
    }

    /// The URL of the Z printed under `number` on `gateway_fn`.
    pub fn url(&self, gateway_fn: &str, number: &str) -> String {
        let base = self.by_register.get(gateway_fn).unwrap_or(&self.base);
        format!(
            "{base}/v1/print/{}?number={}",
            percent_encoded(gateway_fn),
            percent_encoded(number)
        )
    }
}

impl GatewayReader for HttpReader {
    fn z_report(&mut self, gateway_fn: &str, number: &str) -> Result<GatewayZ, String> {
        let (status, text) = match self.agent.get(&self.url(gateway_fn, number)).call() {
            Ok(response) => (response.status(), response.into_string()),
            Err(ureq::Error::Status(status, response)) => (status, response.into_string()),
            Err(e) => return Err(e.to_string()),
        };
        let body: Value = text
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .ok_or_else(|| format!("HTTP {status} без JSON"))?;
        if status != 200 {
            return Err(format!(
                "HTTP {status} {}",
                code_text(body["error_code"].as_str(), "")
            ));
        }
        let figures = &body["z_report"];
        if !figures.is_object() {
            return Err(
                "у відповіді немає z_report (шлюз, зібраний до 2026-12-15, його не віддає)"
                    .to_owned(),
            );
        }
        Ok(GatewayZ {
            report_xml: figures["report_xml"].as_str().map(str::to_owned),
            cash_in_safe_kop: figures["cash_in_safe_kop"].as_i64(),
            opening_cash_mode: figures["opening_cash_mode"].as_str().map(str::to_owned),
        })
    }
}

fn percent_encoded(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

// ── the comparison ──────────────────────────────────────────────────────────

/// One value of a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cell {
    Sum(i64),
    Count(u64),
    Code(String),
    /// The side has no such row.
    Absent,
}

/// What a line says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    Equal,
    Differs,
    /// Shown, not compared, and why.
    NotCompared(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub label: String,
    pub webcheck: Cell,
    pub gateway: Cell,
    pub mark: Mark,
}

/// One shift's comparison.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    pub lines: Vec<Line>,
    /// The allowed differences found, as printed under «Допустимі відмінності».
    pub allowed: Vec<String>,
}

impl Comparison {
    /// The lines that differ — what the verdict counts.
    pub fn differing(&self) -> usize {
        self.lines
            .iter()
            .filter(|l| l.mark == Mark::Differs)
            .count()
    }

    fn push(&mut self, label: String, webcheck: Cell, gateway: Cell, mark: Mark) {
        self.lines.push(Line {
            label,
            webcheck,
            gateway,
            mark,
        });
    }

    fn count(&mut self, label: &str, webcheck: u64, gateway: u64) {
        let mark = if webcheck == gateway {
            Mark::Equal
        } else {
            Mark::Differs
        };
        self.push(
            label.to_owned(),
            Cell::Count(webcheck),
            Cell::Count(gateway),
            mark,
        );
    }

    /// A sum line; a side without the row counts as 0. Unless `always`, a line that is 0 on
    /// both sides is left out.
    fn sum(&mut self, label: String, webcheck: Option<i64>, gateway: Option<i64>, always: bool) {
        let (w, g) = (webcheck.unwrap_or(0), gateway.unwrap_or(0));
        if !always && w == 0 && g == 0 {
            return;
        }
        let mark = if w == g { Mark::Equal } else { Mark::Differs };
        self.push(
            label,
            webcheck.map_or(Cell::Absent, Cell::Sum),
            gateway.map_or(Cell::Absent, Cell::Sum),
            mark,
        );
    }
}

/// A tax-group line: its label and the sum of a row it shows.
type TaxLine = (&'static str, fn(&TaxRow) -> i64);

const Z_NUMBER_NOT_COMPARED: &str = "не порівнюється: у кожної каси своя нумерація";
const DRAWER_CARRIED: &str = "не порівнюється (шлюз переносить залишок)";
const DRAWER_UNKNOWN: &str = "невідомо: зміна шлюзу ще не закрита";

/// Compare WebCheck's Z with the gateway's. `drawer` / `mode` — the gateway's closing drawer of
/// the shift and the mode the shift was opened in (`z_report` of the reprint answer).
///
/// The allowed differences (decided 2026-12-14 from the protocol and WebCheck's own code):
/// (а) WebCheck's zero row of the VAT letter of a composite excise group of the same Z (Б of
/// ГБ) — the gateway writes no such row; (б) payment forms are matched by NAME, any case, and a
/// card's code 2 in WebCheck (its versions before ~April 2025) against 1 in the gateway is not a
/// difference; (в) a drawer the gateway carries between shifts is not compared with WebCheck's,
/// which is the shift's own cash.
pub fn compare(
    webcheck: &ZFigures,
    gateway: &ZFigures,
    drawer: Option<i64>,
    mode: Option<&str>,
) -> Comparison {
    let mut c = Comparison::default();
    c.push(
        "Номер Z".to_owned(),
        webcheck.z_number.map_or(Cell::Absent, Cell::Count),
        gateway.z_number.map_or(Cell::Absent, Cell::Count),
        Mark::NotCompared(Z_NUMBER_NOT_COMPARED),
    );
    c.count("Чеків продажу", webcheck.sales, gateway.sales);
    c.count("Чеків повернення", webcheck.returns, gateway.returns);

    // The tax-group sums, in the order they are printed.
    let tax_lines: [TaxLine; 6] = [
        ("Оборот продажу", |r| r.turnover_in),
        ("Оборот повернень", |r| r.turnover_out),
        ("ПДВ продажу", |r| r.vat_in),
        ("ПДВ повернень", |r| r.vat_out),
        ("Акциз/збір продажу", |r| r.excise_in),
        ("Акциз/збір повернень", |r| r.excise_out),
    ];
    let groups: BTreeSet<u32> = webcheck
        .taxes
        .keys()
        .chain(gateway.taxes.keys())
        .copied()
        .collect();
    for tx in groups {
        let (w, g) = (webcheck.taxes.get(&tx), gateway.taxes.get(&tx));
        let letter = group_letter(tx, w.or(g));
        match (w, g) {
            (Some(row), None) if row.is_zero() => {
                match composite_of(&letter, webcheck) {
                    Some(composite) => c.allowed.push(format!(
                        "(а) група {letter}: рядок з нулями є лише у WebCheck — це літера ПДВ складеної групи {composite}; шлюз такого рядка не пише"
                    )),
                    None => c.push(
                        format!("Група {letter}: рядок з нулями"),
                        Cell::Code("є".to_owned()),
                        Cell::Absent,
                        Mark::Differs,
                    ),
                }
                continue;
            }
            (None, Some(row)) if row.is_zero() => {
                c.push(
                    format!("Група {letter}: рядок з нулями"),
                    Cell::Absent,
                    Cell::Code("є".to_owned()),
                    Mark::Differs,
                );
                continue;
            }
            _ => {}
        }
        for (what, of) in tax_lines {
            c.sum(
                format!("{what}, група {letter}"),
                w.map(of),
                g.map(of),
                false,
            );
        }
    }

    let key = |p: &PayRow| p.name.trim().to_lowercase();
    let mut forms: Vec<String> = webcheck.payments.iter().map(key).collect();
    for p in &gateway.payments {
        if !forms.contains(&key(p)) {
            forms.push(key(p));
        }
    }
    for form in forms {
        let w = webcheck.payments.iter().find(|p| key(p) == form);
        let g = gateway.payments.iter().find(|p| key(p) == form);
        let name = form_name(w.or(g).map_or("", |p| p.name.as_str()));
        c.sum(
            format!("Оплата «{name}», продаж"),
            w.map(|p| p.sum_in),
            g.map(|p| p.sum_in),
            false,
        );
        c.sum(
            format!("Оплата «{name}», повернення"),
            w.map(|p| p.sum_out),
            g.map(|p| p.sum_out),
            false,
        );
        if let (Some(w), Some(g)) = (w, g) {
            let (wc, gc) = (w.code.trim(), g.code.trim());
            if wc == "2" && gc == "1" {
                c.allowed.push(format!(
                    "(б) оплата «{name}»: код форми 2 у WebCheck, 1 у шлюзу — форми оплати звіряються за назвою (WebCheck до ~квітня 2025 писав картці код 2)"
                ));
            } else if wc != gc {
                c.push(
                    format!("Оплата «{name}», код форми"),
                    Cell::Code(code_text(Some(wc), "—")),
                    Cell::Code(code_text(Some(gc), "—")),
                    Mark::Differs,
                );
            }
        }
    }

    c.sum(
        "Службове внесення".to_owned(),
        Some(webcheck.service_in),
        Some(gateway.service_in),
        true,
    );
    c.sum(
        "Службова видача".to_owned(),
        Some(webcheck.service_out),
        Some(gateway.service_out),
        true,
    );
    if webcheck.advances_count != 0 || gateway.advances_count != 0 {
        c.count(
            "Видач готівки з картки",
            webcheck.advances_count,
            gateway.advances_count,
        );
    }
    c.sum(
        "Видано готівки з картки".to_owned(),
        Some(webcheck.advances_sum),
        Some(gateway.advances_sum),
        false,
    );

    let own = webcheck.own_cash();
    let carried = mode.is_some_and(|m| m.trim().eq_ignore_ascii_case("carry"));
    let mark = match drawer {
        _ if carried => {
            c.allowed.push(
                "(в) готівка в касі: шлюз переносить залишок між змінами (режим carry), а WebCheck рахує лише гроші зміни — не порівнюється".to_owned(),
            );
            Mark::NotCompared(DRAWER_CARRIED)
        }
        None => Mark::NotCompared(DRAWER_UNKNOWN),
        Some(cash) if cash == own => Mark::Equal,
        Some(_) => Mark::Differs,
    };
    c.push(
        "Готівка в касі".to_owned(),
        Cell::Sum(own),
        drawer.map_or(Cell::Absent, Cell::Sum),
        mark,
    );
    c
}

/// Rule (а): the composite group of WebCheck's Z whose VAT letter `letter` is (А of ГА / ДА, Б
/// of ГБ / ДБ), if the Z has one.
fn composite_of(letter: &str, webcheck: &ZFigures) -> Option<String> {
    if letter.chars().count() != 1 {
        return None;
    }
    webcheck
        .taxes
        .iter()
        .map(|(tx, row)| group_letter(*tx, Some(row)))
        .find(|composite| composite.chars().count() == 2 && composite.ends_with(letter))
}

/// A tax group's letter as printed: the one the Z names (letters only), else WebCheck's own
/// numbering (`Directorys.cs`, `ABCtoNUM`).
fn group_letter(tx: u32, row: Option<&TaxRow>) -> String {
    let named: String = row
        .and_then(|r| r.letter.as_deref())
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_alphabetic())
        .take(3)
        .collect::<String>()
        .to_uppercase();
    if !named.is_empty() {
        return named;
    }
    let letter = match tx {
        1 => "А",
        2 => "Б",
        3 => "В",
        4 => "ГА",
        5 => "ГБ",
        6 => "ДА",
        7 => "ДБ",
        8 => "Е",
        9 => "Ж",
        10 => "З",
        11 => "К",
        12 => "Л",
        _ => return format!("№{tx}"),
    };
    letter.to_owned()
}

/// A payment form's name as printed: letters, digits, spaces and `- . /`, at most 24.
fn form_name(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '.' | '/'))
        .take(24)
        .collect::<String>()
        .to_uppercase()
}

// ── the report ──────────────────────────────────────────────────────────────

/// Which day's shifts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Day {
    /// `YYYY-MM-DD` (the register PC's own date): the shifts whose Z was made that day.
    Date(String),
    /// The register's last day in the recording.
    Last,
}

/// The two registers: WebCheck's (as recorded) and the gateway's TEST one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub webcheck: String,
    pub gateway: String,
}

/// `YYYY-MM-DD`.
pub fn is_date(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

/// The date of a recorded time (`2026-12-07T10:30:15…+02:00` → `2026-12-07`).
fn date_of(ts: &str) -> &str {
    ts.get(..10).unwrap_or(ts)
}

/// A recorded time as printed (`2026-12-07 10:30:15`).
fn when(ts: &str) -> String {
    match (ts.get(..10), ts.get(11..19)) {
        (Some(day), Some(time)) => format!("{day} {time}"),
        _ => ts.to_owned(),
    }
}

fn push_line(out: &mut String, text: &str) {
    out.push_str(text.trim_end());
    out.push('\n');
}

/// The report of `day` for `pair`: one table per shift closed that day, a line for a shift
/// still open. `files` — the spool files, oldest first; `journal` — the mirror's journal.
pub fn reconcile(
    files: &[PathBuf],
    journal: &str,
    pair: &Pair,
    day: &Day,
    gateway: &mut dyn GatewayReader,
) -> Result<String, String> {
    let shifts = webcheck_shifts(files, &pair.webcheck)?;
    let journal = journal_z_reports(journal);
    let day_of = |shift: &WebcheckShift| {
        shift
            .closed
            .as_ref()
            .map(|z| date_of(&z.ts).to_owned())
            .or_else(|| shift.opened_at.as_deref().map(|ts| date_of(ts).to_owned()))
    };
    let chosen = match day {
        Day::Date(date) => Some(date.clone()),
        Day::Last => shifts.iter().filter_map(day_of).max(),
    };
    let mut out = String::new();
    let Some(chosen) = chosen else {
        push_line(
            &mut out,
            &format!(
                "Звірка Z-звітів: каса WebCheck {} — каса шлюзу {}",
                pair.webcheck, pair.gateway
            ),
        );
        push_line(&mut out, "У записі немає жодної зміни цієї каси WebCheck.");
        return Ok(out);
    };
    push_line(
        &mut out,
        &format!(
            "Звірка Z-звітів за {chosen}: каса WebCheck {} — каса шлюзу {}",
            pair.webcheck, pair.gateway
        ),
    );
    let selected: Vec<&WebcheckShift> = shifts
        .iter()
        .filter(|shift| match &shift.closed {
            Some(z) => date_of(&z.ts) == chosen,
            None => shift
                .opened_at
                .as_deref()
                .is_none_or(|ts| date_of(ts) <= chosen.as_str()),
        })
        .collect();
    if selected.is_empty() {
        push_line(&mut out, "Змін цієї каси за цей день у записі немає.");
        return Ok(out);
    }
    for (index, shift) in selected.iter().enumerate() {
        let number = index + 1;
        out.push('\n');
        let opened = shift.opened_at.as_deref().map_or_else(
            || "відкрита до початку запису".to_owned(),
            |ts| format!("відкрита {}", when(ts)),
        );
        let Some(z) = &shift.closed else {
            push_line(
                &mut out,
                &format!("Зміна {number}: {opened}, ще не закрита — звіряти нічого."),
            );
            continue;
        };
        push_line(
            &mut out,
            &format!("Зміна {number}: {opened}, Z WebCheck {}", when(&z.ts)),
        );
        match shift_comparison(z, &journal, pair, gateway) {
            Ok(comparison) => render(&mut out, &comparison),
            Err(reason) => {
                push_line(&mut out, &format!("  Не звірено: {reason}"));
                push_line(&mut out, "  Підсумок: NOT COMPARED");
            }
        }
    }
    Ok(out)
}

fn shift_comparison(
    z: &ZCall,
    journal: &BTreeMap<(String, u32, u64), GatewayZRef>,
    pair: &Pair,
    gateway: &mut dyn GatewayReader,
) -> Result<Comparison, String> {
    let webcheck = match &z.z {
        WebcheckZ::Recorded(xml) => parse_z(xml, Unit::Hryvnias)
            .map_err(|e| format!("Z-звіт WebCheck у записі не читається ({e})"))?,
        WebcheckZ::NotRecorded(why) => {
            return Err(format!("Z-звіту WebCheck у записі немає: {why}"))
        }
    };
    let number = match journal.get(&(z.ts.clone(), z.pid, z.n)) {
        None => {
            return Err(
                "зеркало ще не надсилало цей Z шлюзу (у журналі зеркала його немає)".to_owned(),
            )
        }
        Some(GatewayZRef::NotIssued(why)) => return Err(format!("шлюз цього Z не видав ({why})")),
        Some(GatewayZRef::Issued(number)) => number,
    };
    let answer = gateway
        .z_report(&pair.gateway, number)
        .map_err(|e| format!("шлюз не віддав свій Z: {e}"))?;
    let xml = answer
        .report_xml
        .as_deref()
        .ok_or_else(|| "у шлюзу не збережено XML цього Z".to_owned())?;
    let ours = parse_z(xml, Unit::Kopecks).map_err(|e| format!("Z шлюзу не читається ({e})"))?;
    Ok(compare(
        &webcheck,
        &ours,
        answer.cash_in_safe_kop,
        answer.opening_cash_mode.as_deref(),
    ))
}

fn render(out: &mut String, c: &Comparison) {
    let width = c
        .lines
        .iter()
        .map(|l| l.label.chars().count())
        .max()
        .unwrap_or(0)
        .max(20)
        + 2;
    push_line(
        out,
        &format!("  {:<width$}{:>12}{:>12}  різниця", "", "WebCheck", "шлюз"),
    );
    for l in &c.lines {
        push_line(
            out,
            &format!(
                "  {:<width$}{:>12}{:>12}  {}",
                l.label,
                cell_text(&l.webcheck),
                cell_text(&l.gateway),
                difference(l)
            ),
        );
    }
    if !c.allowed.is_empty() {
        push_line(out, "  Допустимі відмінності (не рахуються):");
        for allowed in &c.allowed {
            push_line(out, &format!("    {allowed}"));
        }
    }
    let verdict = match c.differing() {
        0 => "EQUAL".to_owned(),
        1 => "DIFFERS (1 line)".to_owned(),
        n => format!("DIFFERS ({n} lines)"),
    };
    push_line(out, &format!("  Підсумок: {verdict}"));
}

fn kopecks_text(value: i128) -> String {
    let sign = if value < 0 { "-" } else { "" };
    let magnitude = value.unsigned_abs();
    format!("{sign}{}.{:02}", magnitude / 100, magnitude % 100)
}

fn cell_text(cell: &Cell) -> String {
    match cell {
        Cell::Sum(v) => kopecks_text(i128::from(*v)),
        Cell::Count(v) => v.to_string(),
        Cell::Code(text) => text.clone(),
        Cell::Absent => "—".to_owned(),
    }
}

/// The difference column: the gateway's value minus WebCheck's.
fn difference(line: &Line) -> String {
    let signed = |d: i128, text: String| if d > 0 { format!("+{text}") } else { text };
    let sum = |cell: &Cell| match cell {
        Cell::Sum(v) => Some(i128::from(*v)),
        Cell::Absent => Some(0),
        _ => None,
    };
    match &line.mark {
        Mark::Equal => String::new(),
        Mark::NotCompared(why) => (*why).to_owned(),
        Mark::Differs => match (&line.webcheck, &line.gateway) {
            (Cell::Count(w), Cell::Count(g)) => {
                let d = i128::from(*g) - i128::from(*w);
                signed(d, d.to_string())
            }
            (w, g) => match (sum(w), sum(g)) {
                (Some(w), Some(g)) => signed(g - w, kopecks_text(g - w)),
                _ => "≠".to_owned(),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(xml_rows: &str, unit: Unit) -> Result<ZFigures, String> {
        parse_z(
            &format!(
                "<RQ V='1'><DAT FN='4000000001' TN='1' V='1'><Z NO='7'>{xml_rows}</Z></DAT></RQ>"
            ),
            unit,
        )
    }

    #[test]
    fn webcheck_sums_are_hryvnias_and_the_gateways_kopecks() {
        let webcheck = z(
            "<IO NM='ГОТІВКА' SMI='1\u{a0}234.56' SMO='0'/>",
            Unit::Hryvnias,
        )
        .unwrap();
        assert_eq!((webcheck.service_in, webcheck.service_out), (123_456, 0));
        assert_eq!(webcheck.z_number, Some(7));
        assert_eq!(webcheck.register.as_deref(), Some("4000000001"));
        let comma = z("<IO SMI='12,5' SMO='-0.05'/>", Unit::Hryvnias).unwrap();
        assert_eq!((comma.service_in, comma.service_out), (1_250, -5));
        let gateway = z("<IO SMI='123456' SMO='0'/>", Unit::Kopecks).unwrap();
        assert_eq!(gateway.service_in, 123_456);
    }

    #[test]
    fn a_sum_that_is_not_one_is_refused_by_name_never_by_value() {
        for (rows, unit) in [
            ("<IO SMI='12.505'/>", Unit::Hryvnias),
            ("<IO SMI='1.234.56'/>", Unit::Hryvnias),
            ("<IO SMI='12.50'/>", Unit::Kopecks),
            ("<IO SMI='-'/>", Unit::Kopecks),
        ] {
            assert_eq!(
                z(rows, unit),
                Err("<IO> SMI: not a sum".to_owned()),
                "{rows}"
            );
        }
        assert_eq!(
            z("<NC NI='x'/>", Unit::Kopecks),
            Err("<NC> NI: not a count".to_owned())
        );
        assert_eq!(
            parse_z("<DAT/>", Unit::Kopecks),
            Err("no <Z> element".to_owned())
        );
        assert_eq!(
            z("<TXS SMI='1'/>", Unit::Kopecks),
            Err("<TXS> without a group number".to_owned())
        );
    }

    #[test]
    fn rows_of_one_group_or_one_form_add_up() {
        let figures = z(
            "<TXS TX='1' SMI='100' TXI='16'/><TXS TX='1' SMI='50' TXI='8'/>\
             <M NM='Готівка' T='0' SMI='100'/><M NM='ГОТІВКА' T='0' SMI='50'/><NC NI='2' NO='0'/>",
            Unit::Kopecks,
        )
        .unwrap();
        assert_eq!(figures.taxes[&1].turnover_in, 150);
        assert_eq!(figures.taxes[&1].vat_in, 24);
        assert_eq!(figures.payments.len(), 1);
        assert_eq!(figures.payments[0].sum_in, 150);
        assert_eq!(figures.sales, 2);
    }

    #[test]
    fn the_drawer_is_counted_as_webcheck_counts_it() {
        let figures = z(
            "<M NM='Готівка' T='0' SMI='1000' SMO='100'/><M NM='Картка' T='1' SMI='5000'/>\
             <IO SMI='300' SMO='200'/><EPZ EPC='1' EPSM='50'/>",
            Unit::Kopecks,
        )
        .unwrap();
        assert_eq!(figures.own_cash(), 1000 - 100 + 300 - 200 - 50);
    }

    #[test]
    fn the_gateway_url_escapes_what_it_carries() {
        let reader = HttpReader::new("http://127.0.0.1:18080/", std::time::Duration::from_secs(1))
            .with_register("4000000002", "http://127.0.0.1:18081");
        assert_eq!(
            reader.url("4000000003", "cOde-01_x"),
            "http://127.0.0.1:18080/v1/print/4000000003?number=cOde-01_x"
        );
        assert_eq!(
            reader.url("4000000002", "a b&c"),
            "http://127.0.0.1:18081/v1/print/4000000002?number=a%20b%26c"
        );
    }

    #[test]
    fn dates_are_checked_for_their_shape() {
        assert!(is_date("2026-12-07"));
        for bad in [
            "2026-12-7",
            "2026/12/07",
            "20261207",
            "2026-12-07T",
            "abcd-ef-gh",
        ] {
            assert!(!is_date(bad), "{bad}");
        }
    }
}
