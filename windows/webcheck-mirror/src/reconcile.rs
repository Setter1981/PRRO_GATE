//! `reconcile` — a day's shifts of one register: WebCheck's Z report beside the gateway's, line
//! by line, every difference counted, the differences known to be harmless listed apart.
//!
//! **WebCheck's side comes from the recording, and only from it.** WebCheck builds its Z
//! (`StringXML.cs`, `ReportXZ`: `<DAT><Z NO><TXS…/><M…/><NC…/><IO…/><EPZ…/></Z></DAT>`, sums in
//! hryvnias with two decimals, `All.Bablo`), keeps it after an accepted `ReportZ`
//! (`ClassFiscal.cs:680`, `All.A.Report`) and hands it out ONCE: as the answer of the next
//! `StatusBarXML()` (`ClassFiscal.cs:1407-1416`). The tee records that answer, so WebCheck's Z is
//! the `ret` of the first `StatusBarXML` the same 1C process makes after the accepted `ReportZ`.
//!
//! **When the recording has no Z, WebCheck's side is the sum of the shift's recorded receipts.**
//! Through the add-in (`AddIn.vk_WebCheck`) 1C is given only the number of receipts and the Z's
//! number (`vk_WebCheck.cs:738`); an X report between the Z and the status read replaces the Z
//! inside WebCheck; 1C may ask no status at all. Then the shift's accepted calls of the register,
//! from the process that opened or closed it, between its open and its Z, are summed as WebCheck
//! writes them into the call (the add-in hands `ClassFiscal` — and writes back — the XML of
//! `Vk.XMLvkToCom`, `Vk.cs:339-394`): receipts by `operationtype` 0 / 1 (the two kinds WebCheck's
//! Z counts, `Reports.cs` `Reprt1..3`), line `sum` per tax letter, `payment` `sum` per form id
//! (named by WebCheck's own default forms, `CreateDB.cs:459-474`) less the change a sale paid
//! above its total gave back from its cash payment ([`give_change`]), service `SumIn` / `SumOut`,
//! cash handed out against a card. VAT and excise are in no recorded call: those lines say
//! "немає в записі" and are not compared — the mirror never computes a tax WebCheck computed.
//!
//! **Through WebCheck's server variant** (`server`) the reply is kept per REGISTER, not per
//! process, until the register's next operation: the Z is what the same process reads for that
//! register next (`Server.StatusBarXML`, or the add-in's `GetDataKKT`). Several 1C processes may
//! work one register there, so a shift's receipts are summed over all of them; how many there
//! were is said beside the comparison.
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
use crate::server::{self, Read};
use crate::spool::{self, SpoolCall, SpoolError};
use crate::translate::{add_in_equivalent, attr, clean_xml, elements, tax_group, ADD_IN_CALL};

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
    /// `false` for a form summed from receipts whose name the recording does not hold (a form
    /// id beyond WebCheck's four default forms): it cannot be matched to a form by name.
    pub named: bool,
}

/// Where WebCheck's figures come from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Source {
    /// A Z report's own XML.
    #[default]
    ZReport,
    /// The sum of the shift's recorded receipts: no VAT, no excise, no form codes.
    Receipts,
}

/// What a Z report states, sums in kopecks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZFigures {
    pub source: Source,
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
                        named: true,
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
const REPORT_BETWEEN: &str =
    "між ReportZ і StatusBarXML був ще один звіт, і WebCheck віддав 1С його замість Z";
/// The server variant's add-in: its `GetDataKKT` is what hands the register's kept reply out.
const NO_REPLY_READ: &str =
    "після закриття зміни 1С не запитала GetDataKKT, а драйвер WebCheck (сервер) віддає Z-звіт лише в ньому";
const REPLY_REPLACED: &str =
    "після ReportZ каса виконала ще одну операцію до запиту стану, і WebCheck (сервер) зберіг відповідь на неї замість Z";

/// WebCheck's Z of a closed shift, as the recording holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebcheckZ {
    /// The Z XML WebCheck handed to 1C.
    Recorded(String),
    /// Not in the recording, and why.
    NotRecorded(&'static str),
}

impl WebcheckZ {
    /// Not in the recording only because 1C has not asked its status read after the Z (yet):
    /// the one case a later look at a growing recording may change.
    pub fn awaits_status_read(&self) -> bool {
        matches!(self, Self::NotRecorded(why) if [NO_STATUS_READ, NO_REPLY_READ].contains(why))
    }
}

/// A short code for why WebCheck's Z is not in the recording (a [`WebcheckZ::NotRecorded`]
/// reason): `NO_STATUS_READ`, `VIA_ADD_IN`, `NOT_A_REPORT`, `REPORT_BETWEEN`; of the server
/// variant also `NO_REPLY_READ`, `REPLY_REPLACED`.
pub fn not_recorded_code(why: &str) -> &'static str {
    match why {
        NO_REPLY_READ => "NO_REPLY_READ",
        REPLY_REPLACED => "REPLY_REPLACED",
        NO_STATUS_READ => "NO_STATUS_READ",
        VIA_ADD_IN => "VIA_ADD_IN",
        NOT_A_REPORT => "NOT_A_REPORT",
        REPORT_BETWEEN => "REPORT_BETWEEN",
        _ => "OTHER",
    }
}

/// The accepted `ReportZ` that closed a shift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZCall {
    /// The recorded call's identity (`ts`, `pid`, `n`) — also its key in the mirror's journal.
    pub ts: String,
    pub pid: u32,
    pub n: u64,
    pub z: WebcheckZ,
    /// `shiftCashInOut="1"`: WebCheck took all cash out before the Z (`ClassFiscal.cs:601-606`,
    /// `CashInOut(SumOut = Nal())`) — a withdrawal no recorded call shows.
    pub cash_out_all: bool,
    /// The Z's number as the add-in hands it back (`CloseShift` parameter 3, the shift's number,
    /// `vk_WebCheck.cs:729`); `None` through the COM object.
    pub z_number: Option<u64>,
}

/// A recorded call that moves the shift's money, as WebCheck accepted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Movement {
    /// A sale or a return: (tax group, line `sum`) and (payment form id, payment `sum`), kopecks.
    Receipt {
        returned: bool,
        lines: Vec<(u32, i64)>,
        payments: Vec<(u32, i64)>,
    },
    /// A service deposit or withdrawal (`SumIn` / `SumOut`).
    Service { sum_in: i64, sum_out: i64 },
    /// Cash handed out against a card.
    Advance { sum: i64 },
    /// A call WebCheck accepted that cannot be read: the shift cannot be summed (the code).
    Unreadable(&'static str),
}

/// One shift of WebCheck's register, as the recording shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebcheckShift {
    /// When the accepted `OpenShift` was called; `None` when the recording starts mid-shift.
    pub opened_at: Option<String>,
    /// The process that opened it.
    pub opened_by: Option<u32>,
    /// The accepted `ReportZ`; `None` while the shift is open.
    pub closed: Option<ZCall>,
    /// The register's accepted money calls between the open and the Z.
    pub movements: Vec<Moved>,
    /// A call of the shift came through WebCheck's server variant.
    pub server: bool,
    /// The processes the register's accepted calls of the shift came from.
    pub processes: BTreeSet<u32>,
}

impl WebcheckShift {
    fn new(opened_at: Option<String>, opened_by: Option<u32>) -> Self {
        Self {
            opened_at,
            opened_by,
            closed: None,
            movements: Vec::new(),
            server: false,
            processes: BTreeSet::new(),
        }
    }

    /// An accepted call of the shift.
    fn seen(&mut self, pid: u32, way: WayIn) {
        self.processes.insert(pid);
        self.server |= way.is_server();
    }
}

/// A money call of a shift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub pid: u32,
    /// Through WebCheck's server variant.
    pub server: bool,
    pub movement: Movement,
}

/// How a call reached WebCheck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WayIn {
    Com,
    AddIn,
    Server,
    ServerAddIn,
}

impl WayIn {
    fn is_server(self) -> bool {
        matches!(self, Self::Server | Self::ServerAddIn)
    }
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
    // The server variant keeps its replies per register: the shift whose Z is the reply this
    // register keeps now, and the process that made it (another one's read may be of a reply of
    // its own).
    let mut kept_z: Option<(usize, u32)> = None;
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
            if let Some(reply) = server::kept_reply(&call) {
                if let Some((at, pid)) = kept_z {
                    if reply.register == webcheck_fn && call.pid == pid {
                        kept_z = None;
                        if let Some(closed) = shifts[at].closed.as_mut() {
                            closed.z = z_answer(Some(&reply.text), webcheck_fn);
                        }
                    }
                }
                continue;
            }
            // The call as the first entrance's, how it came, and — through the server variant —
            // the register it names and why its document cannot be read, if it cannot.
            let (call, way, register, problem) = match server::read(&call) {
                Read::Other | Read::Unknown(_) => continue,
                Read::Fiscal(restated) => {
                    let register = restated.register();
                    if register.as_deref() == Some(webcheck_fn) {
                        // Refused or not, its reply is what the register keeps now.
                        if let Some((at, _)) = kept_z.take() {
                            if let Some(closed) = shifts[at].closed.as_mut() {
                                closed.z = WebcheckZ::NotRecorded(REPLY_REPLACED);
                            }
                        }
                    }
                    let way = if restated.add_in {
                        WayIn::ServerAddIn
                    } else {
                        WayIn::Server
                    };
                    let restated = *restated;
                    (restated.call, way, register, restated.problem)
                }
                Read::NotServer if call.verb == ADD_IN_CALL => match add_in_equivalent(&call) {
                    Some(equivalent) => (equivalent, WayIn::AddIn, None, None),
                    None => continue,
                },
                Read::NotServer => (call, WayIn::Com, None, None),
            };
            let verb = call.verb.as_str();
            let money = matches!(verb, "FiscalReceipt" | "CashInOut" | "EPZtoCash");
            // Only what WebCheck accepted made a document: a refusal or a throw moved nothing.
            if !(money || matches!(verb, "OpenShift" | "ReportZ" | "ReportX")) || !call.accepted() {
                continue;
            }
            let register = register.or_else(|| call_register(&call));
            if register.as_deref() != Some(webcheck_fn) {
                if !way.is_server() && matches!(verb, "ReportZ" | "ReportX") {
                    // Another register's report in the same WebCheck replaces a pending one.
                    report_made(&mut pending, &mut shifts, call.pid);
                }
                continue;
            }
            match verb {
                "OpenShift" => {
                    if open.is_some() {
                        // WebCheck opens no shift over an open one: that one was closed by a Z
                        // the recording does not have — there is nothing to compare it by.
                        shifts.pop();
                    }
                    let mut shift = WebcheckShift::new(Some(call.ts.clone()), Some(call.pid));
                    shift.seen(call.pid, way);
                    shifts.push(shift);
                    open = Some(shifts.len() - 1);
                }
                "ReportZ" => {
                    if !way.is_server() {
                        report_made(&mut pending, &mut shifts, call.pid);
                    }
                    let at = open.take().unwrap_or_else(|| {
                        shifts.push(WebcheckShift::new(None, None));
                        shifts.len() - 1
                    });
                    shifts[at].seen(call.pid, way);
                    shifts[at].closed = Some(ZCall {
                        ts: call.ts.clone(),
                        pid: call.pid,
                        n: call.n,
                        z: WebcheckZ::NotRecorded(match way {
                            WayIn::Com | WayIn::Server => NO_STATUS_READ,
                            WayIn::AddIn => VIA_ADD_IN,
                            WayIn::ServerAddIn => NO_REPLY_READ,
                        }),
                        cash_out_all: parameters_of(&call, "shiftcashinout").as_deref()
                            == Some("1"),
                        z_number: if way == WayIn::AddIn {
                            call.out
                                .as_ref()
                                .and_then(|out| out.get(3)?.as_deref()?.trim().parse().ok())
                        } else {
                            None
                        },
                    });
                    match way {
                        WayIn::Com => {
                            pending.insert(call.pid, Pending::Z(at));
                        }
                        WayIn::AddIn => {}
                        WayIn::Server | WayIn::ServerAddIn => kept_z = Some((at, call.pid)),
                    }
                }
                "ReportX" => {
                    if !way.is_server() {
                        report_made(&mut pending, &mut shifts, call.pid);
                    }
                    if let Some(at) = open {
                        shifts[at].seen(call.pid, way);
                    }
                }
                _ => {
                    let Some(at) = open else { continue };
                    shifts[at].seen(call.pid, way);
                    let movement = match problem {
                        Some((code, _)) => Some(Movement::Unreadable(code)),
                        None => movement_of(&call),
                    };
                    if let Some(movement) = movement {
                        shifts[at].movements.push(Moved {
                            pid: call.pid,
                            server: way.is_server(),
                            movement,
                        });
                    }
                }
            }
        }
    }
    Ok(shifts)
}

/// A report other than the awaited Z was made in process `pid`: WebCheck now holds that one, so
/// a Z this process still owed its status read is not coming.
fn report_made(pending: &mut BTreeMap<u32, Pending>, shifts: &mut [WebcheckShift], pid: u32) {
    if let Some(Pending::Z(at)) = pending.insert(pid, Pending::Other) {
        if let Some(closed) = shifts[at].closed.as_mut() {
            closed.z = WebcheckZ::NotRecorded(REPORT_BETWEEN);
        }
    }
}

/// The register a recorded call names: a receipt's `<check fn>`, every other call's
/// `Parameters/@fn`.
fn call_register(call: &SpoolCall) -> Option<String> {
    if call.verb == "FiscalReceipt" {
        let xml = call.args.first()?.as_deref()?;
        let cleaned = clean_xml(xml);
        let doc = roxmltree::Document::parse(&cleaned).ok()?;
        return attr(doc.root_element(), "fn")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
    }
    parameters_of(call, "fn")
}

/// An attribute of a recorded `<InputParameters><Parameters …/>` call, trimmed, non-empty.
fn parameters_of(call: &SpoolCall, name: &str) -> Option<String> {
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
        .and_then(|n| attr(n, name))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// What an accepted money call of the register moved, as its recorded XML says — the XML
/// WebCheck itself read (through the add-in: the `<Check>` of `Vk.XMLvkToCom`, `Vk.cs:339-394`).
/// `None` for a document WebCheck's Z does not count (`operationtype` 8).
fn movement_of(call: &SpoolCall) -> Option<Movement> {
    use Movement::Unreadable;
    let Some(xml) = call.args.first().and_then(|a| a.as_deref()) else {
        return Some(Unreadable("NO_ARGUMENT"));
    };
    let cleaned = clean_xml(xml);
    let Ok(doc) = roxmltree::Document::parse(&cleaned) else {
        return Some(Unreadable("XML_NOT_WELL_FORMED"));
    };
    let root = doc.root_element();
    if call.verb == "FiscalReceipt" {
        return receipt_movement(root);
    }
    let Some(parameters) = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("parameters"))
    else {
        return Some(Unreadable("UNEXPECTED_ROOT"));
    };
    let sum = |name: &str| match attr(parameters, name).map(str::trim) {
        None | Some("") => Ok(0),
        Some(text) => recorded_sum(text),
    };
    Some(if call.verb == "CashInOut" {
        // `SumIn` is read first, as WebCheck does (`StringXML.cs`, `DealCheck`).
        match (sum("sumin"), sum("sumout")) {
            (Ok(sum_in), _) if sum_in > 0 => Movement::Service { sum_in, sum_out: 0 },
            (Ok(_), Ok(sum_out)) if sum_out > 0 => Movement::Service { sum_in: 0, sum_out },
            (Err(code), _) | (_, Err(code)) => Unreadable(code),
            _ => Unreadable("NO_AMOUNT"),
        }
    } else {
        match sum("sum") {
            Ok(sum) if sum > 0 => Movement::Advance { sum },
            Ok(_) => Unreadable("NO_AMOUNT"),
            Err(code) => Unreadable(code),
        }
    })
}

/// A recorded receipt: lines and payments as written in it.
fn receipt_movement(check: roxmltree::Node<'_, '_>) -> Option<Movement> {
    use Movement::Unreadable;
    let paid = |payment: roxmltree::Node<'_, '_>| -> Result<(u32, i64), &'static str> {
        let id = attr(payment, "id")
            .map_or("", str::trim)
            .parse::<u32>()
            .map_err(|_| "BAD_PAYMENT")?;
        Ok((id, recorded_sum(attr(payment, "sum").unwrap_or(""))?))
    };
    let returned = match attr(check, "operationtype").map_or("", str::trim) {
        "0" => false,
        "1" => true,
        // The receipt form of a cash advance: its one payment is the cash handed out.
        "-8" => {
            let mut paid_sums = Vec::new();
            for payment in elements(check, "payment") {
                match paid(payment) {
                    Ok((_, 0)) => {}
                    Ok((_, sum)) => paid_sums.push(sum),
                    Err(code) => return Some(Unreadable(code)),
                }
            }
            return Some(match paid_sums.as_slice() {
                [sum] => Movement::Advance { sum: *sum },
                _ => Unreadable("EPZ_MALFORMED"),
            });
        }
        // WebCheck's Z counts documents of kind 0 and 1 only (`Reports.cs`, `Reprt1..3`).
        "8" | "+8" => return None,
        _ => return Some(Unreadable("OPERATION_TYPE_UNKNOWN")),
    };
    let mut lines = Vec::new();
    for good in elements(check, "good") {
        let tax = match tax_group(attr(good, "taxrate").unwrap_or("")) {
            Ok(tax) => u32::from(tax),
            Err(code) => return Some(Unreadable(code)),
        };
        match recorded_sum(attr(good, "sum").unwrap_or("")) {
            Ok(sum) => lines.push((tax, sum)),
            Err(code) => return Some(Unreadable(code)),
        }
    }
    let mut payments = Vec::new();
    for payment in elements(check, "payment") {
        match paid(payment) {
            // 1C lists every form and leaves the unused ones at zero.
            Ok((_, 0)) => {}
            Ok(leg) => payments.push(leg),
            Err(code) => return Some(Unreadable(code)),
        }
    }
    if !returned {
        if let Err(code) = give_change(&lines, &mut payments) {
            return Some(Unreadable(code));
        }
    }
    Some(Movement::Receipt {
        returned,
        lines,
        payments,
    })
}

/// A sale paid above its lines' total: the excess is change, handed back in cash — not cash
/// the form took and not cash left in the drawer. The mirror sends the gateway the payments as
/// recorded; the gateway gives the excess back from ONE cash leg, the one with the largest sum
/// (the earliest on a tie), and counts that leg net in its Z and its drawer
/// (`rust/prro/src/runtime/ingress/convert.rs`, "Change — a SELL paid above what is owed";
/// WebCheck writes the leg as handed over with the change beside it, `StringXML.cs:869-879`).
/// The same here: that leg (WebCheck's form 1, its cash) loses the change. `Err(code)` when
/// there is no cash leg to give it from, or it is smaller than the change — what WebCheck
/// counted then is not guessed. An exact payment is left as it is.
fn give_change(lines: &[(u32, i64)], payments: &mut Vec<(u32, i64)>) -> Result<(), &'static str> {
    let owed: i128 = lines.iter().map(|(_, sum)| i128::from(*sum)).sum();
    let paid: i128 = payments.iter().map(|(_, sum)| i128::from(*sum)).sum();
    if paid <= owed {
        return Ok(());
    }
    let change = i64::try_from(paid - owed).map_err(|_| "BAD_NUMBER")?;
    let mut from: Option<usize> = None;
    for (at, (id, sum)) in payments.iter().enumerate() {
        if *id == 1 && from.is_none_or(|best| *sum > payments[best].1) {
            from = Some(at);
        }
    }
    match from {
        Some(at) if change <= payments[at].1 => {
            payments[at].1 -= change;
            if payments[at].1 == 0 {
                payments.remove(at);
            }
            Ok(())
        }
        _ => Err("CHANGE_WITHOUT_CASH"),
    }
}

/// A recorded amount (hryvnias) in kopecks; the error is a code, never the value.
fn recorded_sum(text: &str) -> Result<i64, &'static str> {
    match decimal::kopecks(text) {
        Ok(kopecks) => i64::try_from(kopecks).map_err(|_| "BAD_NUMBER"),
        Err(decimal::DecimalError::TooPrecise) => Err("TOO_PRECISE"),
        Err(_) => Err("BAD_NUMBER"),
    }
}

/// WebCheck's own default payment forms (`CreateDB.cs:459-474`) — the gateway ships the same
/// four (`runtime/bootstrap.rs`, `DEFAULT_PAYMENT_METHODS`). A receipt names a form by id only.
fn default_form_name(id: u32) -> Option<&'static str> {
    match id {
        1 => Some("Готівка"),
        2 => Some("Картка"),
        3 => Some("Кредит"),
        4 => Some("Сертифікат"),
        _ => None,
    }
}

/// WebCheck's side summed from the shift's recorded calls (see the module doc): the calls of
/// the process that opened or closed the shift, and every call through the server variant,
/// whatever its process. Returns the figures and how many of the register's calls in the shift
/// came from another process and were left out; `Err(code)` when a call that moved money cannot
/// be read.
pub fn receipts_sum(shift: &WebcheckShift, z: &ZCall) -> Result<(ZFigures, usize), &'static str> {
    let mut figures = ZFigures {
        source: Source::Receipts,
        z_number: z.z_number,
        ..ZFigures::default()
    };
    let mut left_out = 0;
    for moved in &shift.movements {
        // Several 1C processes work one register through the server variant: there the register
        // alone says whose shift a call is.
        if !moved.server && shift.opened_by != Some(moved.pid) && z.pid != moved.pid {
            left_out += 1;
            continue;
        }
        match &moved.movement {
            Movement::Receipt {
                returned,
                lines,
                payments,
            } => {
                if *returned {
                    figures.returns += 1;
                } else {
                    figures.sales += 1;
                }
                for (tax, sum) in lines {
                    let row = figures.taxes.entry(*tax).or_default();
                    if *returned {
                        row.turnover_out += sum;
                    } else {
                        row.turnover_in += sum;
                    }
                }
                for (id, sum) in payments {
                    let name =
                        default_form_name(*id).map_or_else(|| format!("форма {id}"), str::to_owned);
                    let at = match figures.payments.iter().position(|p| p.name == name) {
                        Some(at) => at,
                        None => {
                            figures.payments.push(PayRow {
                                name,
                                // WebCheck's form 1 is its cash (`Directorys.cs`, `PayISCASH`).
                                code: if *id == 1 { "0" } else { "" }.to_owned(),
                                named: default_form_name(*id).is_some(),
                                ..PayRow::default()
                            });
                            figures.payments.len() - 1
                        }
                    };
                    if *returned {
                        figures.payments[at].sum_out += sum;
                    } else {
                        figures.payments[at].sum_in += sum;
                    }
                }
            }
            Movement::Service { sum_in, sum_out } => {
                figures.service_in += sum_in;
                figures.service_out += sum_out;
            }
            Movement::Advance { sum } => {
                figures.advances_count += 1;
                figures.advances_sum += sum;
            }
            Movement::Unreadable(code) => return Err(*code),
        }
    }
    if z.cash_out_all {
        // WebCheck's own withdrawal before the Z: whatever its drawer held (`All.Nal()`).
        let cash = figures.own_cash();
        if cash > 0 {
            figures.service_out += cash;
        }
    }
    Ok((figures, left_out))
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

/// Why the gateway's Z was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZReadError {
    /// The gateway answered, and its answer gives no Z: asked again, it would say the same.
    Refused(String),
    /// No answer of the gateway's: not reached, timed out, not its JSON, or its own failure
    /// (HTTP 5xx). Asked again later, it may answer.
    Unanswered(String),
}

/// The gateway's read-only side, as the reconciliation sees it.
pub trait GatewayReader {
    /// The Z report of the gateway's register `gateway_fn` printed under `number`.
    fn z_report(&mut self, gateway_fn: &str, number: &str) -> Result<GatewayZ, String>;

    /// As [`Self::z_report`], telling a refusal from no answer at all; the error's text is the
    /// same. By default every error is a refusal.
    fn z_report_answered(
        &mut self,
        gateway_fn: &str,
        number: &str,
    ) -> Result<GatewayZ, ZReadError> {
        self.z_report(gateway_fn, number)
            .map_err(ZReadError::Refused)
    }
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
        self.z_report_answered(gateway_fn, number)
            .map_err(|(ZReadError::Refused(e) | ZReadError::Unanswered(e))| e)
    }

    fn z_report_answered(
        &mut self,
        gateway_fn: &str,
        number: &str,
    ) -> Result<GatewayZ, ZReadError> {
        use ZReadError::{Refused, Unanswered};
        let (status, text) = match self.agent.get(&self.url(gateway_fn, number)).call() {
            Ok(response) => (response.status(), response.into_string()),
            Err(ureq::Error::Status(status, response)) => (status, response.into_string()),
            Err(e) => return Err(Unanswered(e.to_string())),
        };
        let body: Value = text
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .ok_or_else(|| Unanswered(format!("HTTP {status} без JSON")))?;
        if status != 200 {
            let text = format!(
                "HTTP {status} {}",
                code_text(body["error_code"].as_str(), "")
            );
            return Err(if (500..=599).contains(&status) {
                Unanswered(text)
            } else {
                Refused(text)
            });
        }
        let figures = &body["z_report"];
        if !figures.is_object() {
            return Err(Refused(
                "у відповіді немає z_report (шлюз, зібраний до 2026-12-15, його не віддає)"
                    .to_owned(),
            ));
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

/// A tax-group line: its label, the sum of a row it shows, and whether receipts record it.
type TaxLine = (&'static str, fn(&TaxRow) -> i64, bool);

const Z_NUMBER_NOT_COMPARED: &str = "не порівнюється: у кожної каси своя нумерація";
const DRAWER_CARRIED: &str = "не порівнюється (шлюз переносить залишок)";
const DRAWER_UNKNOWN: &str = "невідомо: зміна шлюзу ще не закрита";
/// A figure no recorded call holds (WebCheck's side summed from receipts): neither equal nor
/// different.
const NOT_RECORDED: &str = "немає в записі";
const FORM_NAME_NOT_RECORDED: &str = "назви форми немає в записі";
const FORM_NOT_MATCHED: &str = "не зіставити: у WebCheck форма без назви в записі";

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
        ("Оборот продажу", |r| r.turnover_in, true),
        ("Оборот повернень", |r| r.turnover_out, true),
        ("ПДВ продажу", |r| r.vat_in, false),
        ("ПДВ повернень", |r| r.vat_out, false),
        ("Акциз/збір продажу", |r| r.excise_in, false),
        ("Акциз/збір повернень", |r| r.excise_out, false),
    ];
    let from_receipts = webcheck.source == Source::Receipts;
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
        for (what, of, in_receipts) in tax_lines {
            let label = format!("{what}, група {letter}");
            if from_receipts && !in_receipts {
                // WebCheck computes VAT and excise itself; no recorded call holds them, and the
                // mirror does not compute them in its place.
                match g.map(of) {
                    Some(value) if value != 0 => c.push(
                        label,
                        Cell::Absent,
                        Cell::Sum(value),
                        Mark::NotCompared(NOT_RECORDED),
                    ),
                    _ => {}
                }
                continue;
            }
            c.sum(label, w.map(of), g.map(of), false);
        }
    }

    // A form summed from receipts without a recorded name never matches a name.
    let key = |p: &PayRow| {
        if p.named {
            p.name.trim().to_lowercase()
        } else {
            format!("\u{1}{}", p.name)
        }
    };
    let unnamed = webcheck.payments.iter().any(|p| !p.named);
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
        let unmatched = match (w, g) {
            (Some(w), None) if !w.named => Some(FORM_NAME_NOT_RECORDED),
            (None, Some(_)) if unnamed => Some(FORM_NOT_MATCHED),
            _ => None,
        };
        if let Some(why) = unmatched {
            let side = w.or(g).map_or((0, 0), |p| (p.sum_in, p.sum_out));
            for (direction, value) in [("продаж", side.0), ("повернення", side.1)] {
                if value == 0 {
                    continue;
                }
                let (webcheck_cell, gateway_cell) = if w.is_some() {
                    (Cell::Sum(value), Cell::Absent)
                } else {
                    (Cell::Absent, Cell::Sum(value))
                };
                c.push(
                    format!("Оплата «{name}», {direction}"),
                    webcheck_cell,
                    gateway_cell,
                    Mark::NotCompared(why),
                );
            }
            continue;
        }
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
        // A receipt names its form by id only: there is no WebCheck code to compare.
        if let (Some(w), Some(g), false) = (w, g, from_receipts) {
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
pub(crate) fn when(ts: &str) -> String {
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
        let check = check_shift(shift, z, &journal, pair, gateway);
        match check.summed_because {
            None => push_line(&mut out, "  WebCheck: за Z-звітом із запису"),
            Some(why) => {
                push_line(
                    &mut out,
                    "  WebCheck: за сумою чеків запису (Z у записі немає)",
                );
                push_line(&mut out, &format!("  Чому: {why}"));
            }
        }
        if let Some(processes) = check.server_processes {
            push_line(
                &mut out,
                &format!("  Через серверний варіант WebCheck; процесів 1С у зміні: {processes}"),
            );
        }
        if check.left_out > 0 {
            push_line(
                &mut out,
                &format!(
                    "  Не враховано викликів цієї каси з іншого процесу 1С: {}",
                    check.left_out
                ),
            );
        }
        match &check.outcome {
            Ok(comparison) => render(&mut out, comparison),
            Err(not) => {
                push_line(&mut out, &format!("  Не звірено: {}", not.reason));
                push_line(&mut out, "  Підсумок: NOT COMPARED");
            }
        }
    }
    Ok(out)
}

/// Why a closed shift is not compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotCompared {
    /// As the report prints it after «Не звірено:».
    pub reason: String,
    /// The gateway did not answer the Z query at all ([`ZReadError::Unanswered`]): asked again
    /// later, the shift may well be compared. Every other reason is in the data itself.
    pub unanswered: bool,
}

/// One closed shift, compared — by the `reconcile` command and by the mirror itself
/// (`auto_reconcile`), with the same code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShiftCheck {
    /// `None`: WebCheck's side is its own Z from the recording. `Some(why)`: the Z is not in the
    /// recording (why), so WebCheck's side is summed from the shift's recorded calls.
    pub summed_because: Option<&'static str>,
    /// Calls of the register from another 1C process, left out of the sum.
    pub left_out: usize,
    /// For a shift with calls through WebCheck's server variant: how many processes the
    /// register's calls of the shift came from.
    pub server_processes: Option<usize>,
    pub outcome: Result<Comparison, NotCompared>,
}

/// Compare one closed shift of WebCheck's (`shift`, closed by `z`) with the gateway's Z the
/// mirror's journal names for that `ReportZ` (`journal`: [`journal_z_reports`]).
pub fn check_shift(
    shift: &WebcheckShift,
    z: &ZCall,
    journal: &BTreeMap<(String, u32, u64), GatewayZRef>,
    pair: &Pair,
    gateway: &mut dyn GatewayReader,
) -> ShiftCheck {
    let summed_because = match &z.z {
        WebcheckZ::Recorded(_) => None,
        WebcheckZ::NotRecorded(why) => Some(*why),
    };
    let mut left_out = 0;
    let outcome = compared(shift, z, journal, pair, gateway, &mut left_out);
    ShiftCheck {
        summed_because,
        left_out,
        server_processes: shift.server.then_some(shift.processes.len()),
        outcome,
    }
}

fn compared(
    shift: &WebcheckShift,
    z: &ZCall,
    journal: &BTreeMap<(String, u32, u64), GatewayZRef>,
    pair: &Pair,
    gateway: &mut dyn GatewayReader,
    left_out: &mut usize,
) -> Result<Comparison, NotCompared> {
    let because = |reason: String| NotCompared {
        reason,
        unanswered: false,
    };
    let webcheck = match &z.z {
        WebcheckZ::Recorded(xml) => parse_z(xml, Unit::Hryvnias)
            .map_err(|e| because(format!("Z-звіт WebCheck у записі не читається ({e})")))?,
        WebcheckZ::NotRecorded(_) => {
            let (figures, others) = receipts_sum(shift, z).map_err(|code| {
                because(format!("виклик WebCheck у записі не читається ({code})"))
            })?;
            *left_out = others;
            figures
        }
    };
    let number = match journal.get(&(z.ts.clone(), z.pid, z.n)) {
        None => {
            return Err(because(
                "зеркало ще не надсилало цей Z шлюзу (у журналі зеркала його немає)".to_owned(),
            ))
        }
        Some(GatewayZRef::NotIssued(why)) => {
            return Err(because(format!("шлюз цього Z не видав ({why})")))
        }
        Some(GatewayZRef::Issued(number)) => number,
    };
    let answer = gateway
        .z_report_answered(&pair.gateway, number)
        .map_err(|e| match e {
            ZReadError::Refused(e) => because(format!("шлюз не віддав свій Z: {e}")),
            ZReadError::Unanswered(e) => NotCompared {
                reason: format!("шлюз не віддав свій Z: {e}"),
                unanswered: true,
            },
        })?;
    let xml = answer
        .report_xml
        .as_deref()
        .ok_or_else(|| because("у шлюзу не збережено XML цього Z".to_owned()))?;
    let ours =
        parse_z(xml, Unit::Kopecks).map_err(|e| because(format!("Z шлюзу не читається ({e})")))?;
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

pub(crate) fn cell_text(cell: &Cell) -> String {
    match cell {
        Cell::Sum(v) => kopecks_text(i128::from(*v)),
        Cell::Count(v) => v.to_string(),
        Cell::Code(text) => text.clone(),
        Cell::Absent => "—".to_owned(),
    }
}

/// The difference column: the gateway's value minus WebCheck's.
pub(crate) fn difference(line: &Line) -> String {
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
