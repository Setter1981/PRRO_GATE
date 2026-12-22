//! One recorded WebCheck call → what to send to the gateway (or why nothing is sent).
//!
//! Grounded in the decompiled WebCheck 6.0.8 (`docs/webcheck_reverse_v2/WebCheck/`,
//! `ClassFiscal.cs` for the verbs, `StringXML.cs` for the `<check>` grammar) and in the
//! gateway's ingress contract (`rust/prro/src/runtime/ingress/dto.rs`, `convert.rs`).
//!
//! The rule for everything this module cannot translate FAITHFULLY: it does not guess. The call
//! is reported as not mirrored, with a code, so a day's summary shows how much of the real
//! traffic the gateway's ingress cannot express yet — that count is a result of the parallel
//! run, not a failure of it.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::decimal::{self, DecimalError};
use crate::heartbeat::TRANSLATION_GAP_CODES;
use crate::spool::SpoolCall;

/// The gateway's wire schema version (`dto.rs`, `SCHEMA_VERSION`).
pub const SCHEMA_VERSION: &str = "1.0";

/// What the runner does with a call 1C made through WebCheck's SERVER variant that translates
/// (`--server-entrance`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ServerEntrance {
    /// Send it, as a call through the first entrance.
    #[default]
    Send,
    /// Journal what would go (`SERVER_SHOW_ONLY`), send nothing.
    Show,
}

impl ServerEntrance {
    /// `send` | `show`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "send" => Some(Self::Send),
            "show" => Some(Self::Show),
            _ => None,
        }
    }
}

/// What the operator configures.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Fiscal number seen in the spool (the production register) → the TEST fiscal number the
    /// gateway serves. A call for a number that is not listed is never mirrored.
    pub fn_map: BTreeMap<String, String>,
    /// WebCheck payment-form id → gateway payment type (`CASH`, `CASHLESS_1`…, or `FORM:n`
    /// for the gateway's form number n). WebCheck's form
    /// 1 is cash by construction (`Directorys.cs`, `PayISCASH`); the others are rows of the
    /// register's own `PayForms` table. [`Config::new`] maps the four default forms.
    pub pay_map: BTreeMap<u32, String>,
    /// Cashier (tax number) named in the spool → cashier registered on the gateway. Optional:
    /// a cashier that is not listed is sent as it is. For a rehearsal where the gateway holds
    /// another cashier's key than the one 1C works under.
    pub cashier_map: BTreeMap<String, String>,
    /// REHEARSAL: also mirror the calls WebCheck answered `false` to. For a stand where
    /// WebCheck cannot work at all (its DPS client cannot reach the demo server) and the point
    /// is to run 1C's real calls through the gateway — not to compare the two.
    pub include_refused: bool,
    /// Leave the card terminal's requisites out of a receipt. A gateway built before it learned
    /// to carry them on an ordinary sale refuses such a receipt whole
    /// (`ACQUIRER_SLIP_DEFERRED`); with this set the receipt goes without them, and says so in
    /// its notes.
    pub drop_acquirer_slip: bool,
    /// Calls through WebCheck's SERVER variant: send them, or only show what would go. Read by
    /// the runner; [`translate`] says the same either way.
    pub server_entrance: ServerEntrance,
}

impl Config {
    /// The cashier the gateway is told, for a cashier named in the spool.
    fn cashier(&self, in_spool: &str) -> String {
        self.cashier_map
            .get(in_spool)
            .cloned()
            .unwrap_or_else(|| in_spool.to_owned())
    }

    /// The configuration with the payment forms both sides ship by default, in the same
    /// order: 1 cash, 2 card, 3 credit, 4 certificate (WebCheck's `PayForms` table and the
    /// gateway's payment slots; the gateway's wire types `CASHLESS_1..3` are slots 2..4,
    /// `convert.rs`, `payment_slot`). A register whose forms differ overrides this with
    /// `--pay-map`; a form beyond 4 stays unmapped until it is given a gateway form
    /// (`--pay-map 5=FORM:5`).
    pub fn new() -> Self {
        let mut pay_map = BTreeMap::new();
        pay_map.insert(1, "CASH".to_owned());
        pay_map.insert(2, "CASHLESS_1".to_owned());
        pay_map.insert(3, "CASHLESS_2".to_owned());
        pay_map.insert(4, "CASHLESS_3".to_owned());
        Self {
            fn_map: BTreeMap::new(),
            pay_map,
            cashier_map: BTreeMap::new(),
            include_refused: false,
            drop_acquirer_slip: false,
            server_entrance: ServerEntrance::Send,
        }
    }
}

/// What the mirror remembers between calls: who opened the shift on each register.
///
/// WebCheck's receipts carry no cashier — the cashier is whoever `OpenShift` named, until the
/// Z report (`OpenShift` reads `OperatorID`, the cashier's tax number; ClassFiscal.cs:341).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    /// Production fiscal number → `OperatorID` of the open shift.
    pub cashier_by_fn: BTreeMap<String, String>,
    /// WebCheck's fiscal number of a receipt → the gateway's fiscal number of the same
    /// receipt, oldest first, at most [`FISCAL_IDS_KEPT`]. A return names its original by
    /// WebCheck's number (`idcancel`); the gateway must be given its own.
    pub fiscal_ids: Vec<(String, String)>,
    /// Process id → the gateway's fiscal number of the receipt that process has just had
    /// mirrored, until WebCheck's number for it is seen (see [`Session::receipt_mirrored`]).
    pub awaiting_check_id: BTreeMap<u32, String>,
}

/// How many receipt-number pairs are remembered. A return of an older receipt goes to the
/// gateway without its reference (and says so).
pub const FISCAL_IDS_KEPT: usize = 5000;

impl Session {
    /// The runner calls this when both sides have issued a receipt for the recorded `call`:
    /// remember that WebCheck's number of it means the gateway's `gateway_fiscal_id`.
    ///
    /// Where WebCheck's number is depends on how 1C reached WebCheck:
    ///
    /// * through the add-in it is in the call itself — the add-in writes it into parameter 5
    ///   of `ProcessCheck` (`vk_WebCheck.cs:915`, `All.NumberTaxVk`), so the pair is made at
    ///   once;
    /// * through the COM object the call returns only `true`; 1C reads the number from the
    ///   `StatusBarXML` it asks next (`CheckID`, `ClassFiscal.cs:1083`), which is where
    ///   [`translate`] completes the pair ([`Session::receipt_mirrored`]).
    pub fn receipt_issued(&mut self, call: &SpoolCall, gateway_fiscal_id: &str) {
        if call.verb == ADD_IN_CALL {
            if let Some(webcheck) = add_in_fiscal_number(call) {
                self.pair(webcheck, gateway_fiscal_id.to_owned());
            }
        } else if through_server(call) {
            // Not paired yet: a process of the server variant may serve several registers.
        } else {
            self.receipt_mirrored(call.pid, gateway_fiscal_id);
        }
    }

    /// The gateway's number of a receipt of process `pid`, kept until WebCheck's own number
    /// for it is seen in a status answer of that process.
    pub fn receipt_mirrored(&mut self, pid: u32, gateway_fiscal_id: &str) {
        self.awaiting_check_id
            .insert(pid, gateway_fiscal_id.to_owned());
    }

    fn pair(&mut self, webcheck: String, gateway: String) {
        self.fiscal_ids.push((webcheck, gateway));
        if self.fiscal_ids.len() > FISCAL_IDS_KEPT {
            let excess = self.fiscal_ids.len() - FISCAL_IDS_KEPT;
            self.fiscal_ids.drain(..excess);
        }
    }

    fn gateway_fiscal_id(&self, webcheck_id: &str) -> Option<&str> {
        self.fiscal_ids
            .iter()
            .rev()
            .find(|(webcheck, _)| webcheck == webcheck_id)
            .map(|(_, gateway)| gateway.as_str())
    }

    /// A status answer of `pid`: if it names a receipt (`CheckID`) and that process has a
    /// mirrored receipt waiting for its number, pair them.
    fn status_seen(&mut self, pid: u32, answer: Option<&str>) {
        let Some(check_id) = answer.and_then(check_id_of) else {
            return;
        };
        let Some(gateway) = self.awaiting_check_id.remove(&pid) else {
            return;
        };
        self.pair(check_id, gateway);
    }
}

/// WebCheck's fiscal number of the receipt an add-in `ProcessCheck` call (method 14) made:
/// parameter 5 as the add-in left it. `None` for any other call, or when it is empty.
fn add_in_fiscal_number(call: &SpoolCall) -> Option<String> {
    if call.verb != ADD_IN_CALL {
        return None;
    }
    let method: u32 = call.args.first()?.as_deref()?.trim().parse().ok()?;
    if method != 14 {
        return None;
    }
    let number = call.out.as_ref()?.get(5)?.as_deref()?.trim();
    (!number.is_empty()).then(|| number.to_owned())
}

/// The `CheckID` attribute of a WebCheck status answer, if it has a non-empty one.
fn check_id_of(answer: &str) -> Option<String> {
    let cleaned = clean_xml(answer);
    let doc = roxmltree::Document::parse(&cleaned).ok()?;
    doc.descendants()
        .filter(|n| n.is_element())
        .find_map(|n| attr(n, "checkid"))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// One thing to do against the gateway.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// POST this command to `/v1/ingress/webcheck`.
    Post(Value),
    /// Take ALL cash out of the drawer: read the gateway's cash on hand, then POST a
    /// `SERVICE_OUT` for that amount (nothing if it is zero). WebCheck does this before a Z
    /// report when 1C passes `shiftCashInOut="1"` (ClassFiscal.cs:601).
    ServiceOutAllCash {
        fiscal_number: String,
        cashier_id: String,
        idempotency_key: String,
    },
}

/// The verdict on one recorded call.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Not a fiscal call (status reads, settings, dialogs). Nothing to mirror.
    Ignored,
    /// A fiscal call that is not sent to the gateway, and why.
    NotMirrored { code: &'static str, detail: String },
    /// Send these, in order. `notes` say what was knowingly left out.
    Mirror {
        steps: Vec<Step>,
        notes: Vec<String>,
    },
}

/// The WebCheck methods that create fiscal documents or switch the register's mode.
const FISCAL_VERBS: [&str; 8] = [
    "OpenShift",
    "FiscalReceipt",
    "ReportZ",
    "ReportX",
    "CashInOut",
    "EPZtoCash",
    "OnlineToOffline",
    "OfflineToOnline",
];

/// Those of [`FISCAL_VERBS`] that switch the register's mode: never sent.
const MODE_SWITCHES: [&str; 2] = ["OnlineToOffline", "OfflineToOnline"];

fn not_mirrored(code: &'static str, detail: impl Into<String>) -> Outcome {
    Outcome::NotMirrored {
        code,
        detail: detail.into(),
    }
}

/// The verb under which the tee records a method call made through WebCheck's
/// equipment-driver add-in (`AddIn.vk_WebCheck`).
pub const ADD_IN_CALL: &str = "AddIn.Call";

/// A call made through the add-in, restated as the `ClassFiscal` call the add-in made of it.
///
/// The add-in converts 1C's driver-style parameters into WebCheck's own XML, calls
/// `ClassFiscal`, and writes that XML back into the parameters (vk_WebCheck.cs, `CallAsFunc`):
/// method 5 `OpenShift`, 6 `CloseShift` (→ `ReportZ`) and 7 `CashInOutcome` (→ `CashInOut`)
/// into parameter 1; 14 `ProcessCheck` (→ `FiscalReceipt`, or `EPZtoCash` for a cash advance)
/// into parameter 2; 18 `PrintXReport` (→ `ReportX`) takes the fiscal number in parameter 0.
/// The method numbers are those of WebCheck 6.0.8 (`vk_WebCheck.Methods`).
///
/// `None` for every other add-in method (settings, status, descriptions) and for anything that
/// is not an add-in call.
pub fn add_in_equivalent(call: &SpoolCall) -> Option<SpoolCall> {
    if call.verb != ADD_IN_CALL {
        return None;
    }
    let method: u32 = call.args.first()?.as_deref()?.trim().parse().ok()?;
    let after = |index: usize| -> Option<String> { call.out.as_ref()?.get(index)?.clone() };
    let (verb, xml) = match method {
        5 => ("OpenShift", after(1)),
        6 => ("ReportZ", after(1)),
        7 => ("CashInOut", after(1)),
        14 => {
            let xml = after(2);
            let cash_advance = xml.as_deref().is_some_and(is_cash_advance);
            (
                if cash_advance {
                    "EPZtoCash"
                } else {
                    "FiscalReceipt"
                },
                xml,
            )
        }
        18 => (
            "ReportX",
            after(0).map(|fiscal_number| {
                format!(
                    "<InputParameters><Parameters fn='{}'/></InputParameters>",
                    fiscal_number.trim().replace(['\'', '<', '&'], "")
                )
            }),
        ),
        _ => return None,
    };
    Some(SpoolCall {
        verb: verb.to_owned(),
        args: xml.map(Some).into_iter().collect(),
        ..call.clone()
    })
}

/// `ProcessCheck` hands a cash advance to `EPZtoCash` when the converted XML's `pc` attribute
/// reads "ВИДАЧА КОШТІВ" (vk_WebCheck.cs, method 14).
fn is_cash_advance(xml: &str) -> bool {
    let cleaned = clean_xml(xml);
    let Ok(doc) = roxmltree::Document::parse(&cleaned) else {
        return false;
    };
    doc.root_element()
        .children()
        .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("parameters"))
        .filter_map(|n| attr(n, "pc"))
        .any(|pc| pc.trim().to_uppercase() == "ВИДАЧА КОШТІВ")
}

// ── the server variant: WebCheck's second entrance ──────────────────────────

/// What the tee puts before the method's name of a call made through the COM class of
/// WebCheck's SERVER variant (`WebCheckServer.ClassFiscal`): `Server.FiscalReceipt`.
pub const SERVER_PREFIX: &str = "Server.";

/// The same for the server variant's equipment-driver add-in (`AddIn.vk_WebCheckServer`):
/// `AddIn.Server.Call`, `AddIn.Server.SetProp`.
pub const SERVER_ADD_IN_PREFIX: &str = "AddIn.Server.";

/// The server class's methods that make no fiscal document and switch no mode. With the eight
/// of [`FISCAL_VERBS`] — it has them all — these are its 31 methods
/// (`windows/webcheck-tee/tools/classfiscalserver_methods.txt`).
const SERVER_OTHER_METHODS: [&str; 23] = [
    "Initialization",
    "Finalization",
    "AddPayForm",
    "UpdatePayFrom",
    "AddPRRO",
    "AddOperator",
    "SendMessage",
    "GetCheckcloudurl",
    "StatusBarXML",
    "GetCurrentStatus",
    "GetSetingsRRO",
    "GetCheck",
    "GetCheckEX",
    "GetShiftStatusEX",
    "GetDocumentsByShift",
    "GetDocumentsByShiftEX",
    "GetShifts",
    "GetShiftsEX",
    "GetCashEX",
    "GetPeriodReport",
    "GetCheckFNbyUID",
    "GetOfflineNumbers",
    "SetSignSettings",
];

/// The equipment driver's methods that make a fiscal document, by the name 1C looks them up
/// under. The server add-in's method NUMBERS are not known, nor what it leaves in its
/// parameters: its calls are told apart by name and none is translated.
const ADD_IN_FISCAL_NAMES: [&str; 5] = [
    "OpenShift",
    "CloseShift",
    "ProcessCheck",
    "CashInOutcome",
    "PrintXReport",
];

/// The equipment driver's other methods.
const ADD_IN_OTHER_NAMES: [&str; 11] = [
    "SetP",
    "GetP",
    "Init",
    "Done",
    "PrintByCheckFn",
    "GetDataKKT",
    "GetCurrentStatus",
    "DeviceTest",
    "GetDescription",
    "GetAdditionalActions",
    "GetVersion",
];

/// Was the call made through WebCheck's SERVER variant (its COM class or its add-in)?
pub fn through_server(call: &SpoolCall) -> bool {
    call.verb.starts_with(SERVER_PREFIX) || call.verb.starts_with(SERVER_ADD_IN_PREFIX)
}

/// A fiscal call made through the server variant's COM class, restated as the `ClassFiscal`
/// call of the same name: the server class has all eight and hands its one string to the first
/// entrance's method of that name (the interface of WebCheck's server entrance). [`translate`]
/// sends it only if it reads completely as that method's XML.
///
/// `None` for every other call.
pub fn server_equivalent(call: &SpoolCall) -> Option<SpoolCall> {
    let method = call.verb.strip_prefix(SERVER_PREFIX)?;
    FISCAL_VERBS.contains(&method).then(|| SpoolCall {
        verb: method.to_owned(),
        ..call.clone()
    })
}

/// A recorded call as the journal and the summary name it: the WebCheck call it stands for,
/// marked with the way in — `ReportZ`, `ReportZ (add-in)`, `ReportZ (server)`; the tee's own
/// verb for a call that stands for none.
pub fn label(call: &SpoolCall) -> String {
    if let Some(equivalent) = add_in_equivalent(call) {
        format!("{} (add-in)", equivalent.verb)
    } else if let Some(equivalent) = server_equivalent(call) {
        format!("{} (server)", equivalent.verb)
    } else {
        call.verb.clone()
    }
}

/// The WebCheck call a [`label`] names, without its way in.
pub fn webcheck_call(label: &str) -> &str {
    label
        .strip_suffix(" (add-in)")
        .or_else(|| label.strip_suffix(" (server)"))
        .unwrap_or(label)
}

/// A call through the server variant's COM class. A fiscal one goes the first entrance's way
/// when its argument reads completely as the first entrance's XML; otherwise nothing is guessed:
/// `SERVER_FORMAT_UNKNOWN`, with what the first entrance's reading stumbled on.
fn server_call(call: &SpoolCall, config: &Config, session: &mut Session) -> Outcome {
    let Some(equivalent) = server_equivalent(call) else {
        let method = call.verb.strip_prefix(SERVER_PREFIX).unwrap_or("");
        return if SERVER_OTHER_METHODS.contains(&method) {
            Outcome::Ignored
        } else {
            not_mirrored(
                "SERVER_METHOD_UNKNOWN",
                format!("{method} is not a method of the server variant this program knows"),
            )
        };
    };
    if call.accepted() && MODE_SWITCHES.contains(&equivalent.verb.as_str()) {
        // Never sent, whatever its argument looks like.
        return mode_switch();
    }
    match fiscal(&equivalent, config, session) {
        Outcome::NotMirrored { code, detail } if TRANSLATION_GAP_CODES.contains(&code) => {
            not_mirrored("SERVER_FORMAT_UNKNOWN", format!("{code}: {detail}"))
        }
        outcome => outcome,
    }
}

/// A call through the server variant's add-in: never translated (its method numbers and what
/// it leaves in its parameters are not known), and a fiscal or unknown one never passed over in
/// silence. The tee records the name 1C looked the method up under, if it did.
fn server_add_in_call(call: &SpoolCall) -> Outcome {
    if call.verb.strip_prefix(SERVER_ADD_IN_PREFIX) == Some("SetProp") {
        return Outcome::Ignored;
    }
    let argument = |index: usize| {
        call.args
            .get(index)
            .and_then(|a| a.as_deref())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let number = argument(0).unwrap_or("?");
    let Some(name) = argument(1) else {
        return not_mirrored(
            "SERVER_ADDIN_METHOD_UNKNOWN",
            format!("method number {number}, no name recorded"),
        );
    };
    let is_one_of = |names: &[&str]| names.iter().any(|n| n.eq_ignore_ascii_case(name));
    if is_one_of(&ADD_IN_FISCAL_NAMES) {
        not_mirrored(
            "SERVER_ADDIN_NOT_TRANSLATED",
            format!("{name}, method number {number}"),
        )
    } else if is_one_of(&ADD_IN_OTHER_NAMES) {
        Outcome::Ignored
    } else {
        not_mirrored(
            "SERVER_ADDIN_METHOD_UNKNOWN",
            format!("{name}, method number {number}"),
        )
    }
}

/// Translate one recorded call. `session` is updated by shift opens and Z reports.
pub fn translate(call: &SpoolCall, config: &Config, session: &mut Session) -> Outcome {
    if call.verb.starts_with(SERVER_ADD_IN_PREFIX) {
        return server_add_in_call(call);
    }
    if call.verb.starts_with(SERVER_PREFIX) {
        return server_call(call, config, session);
    }
    if call.verb == ADD_IN_CALL {
        return match add_in_equivalent(call) {
            Some(equivalent) => translate(&equivalent, config, session),
            None => Outcome::Ignored,
        };
    }
    if call.verb == "StatusBarXML" {
        // Not a fiscal call, but the one place WebCheck tells 1C the number of the receipt
        // it has just issued.
        session.status_seen(call.pid, call.ret.as_deref());
        return Outcome::Ignored;
    }
    if !FISCAL_VERBS.contains(&call.verb.as_str()) {
        return Outcome::Ignored;
    }
    if call.verb == "FiscalReceipt" {
        // A new receipt of this process: a number still awaited belongs to an older one.
        session.awaiting_check_id.remove(&call.pid);
    }
    fiscal(call, config, session)
}

/// One of [`FISCAL_VERBS`], whichever way it came in.
fn fiscal(call: &SpoolCall, config: &Config, session: &mut Session) -> Outcome {
    // In a rehearsal a plain refusal (`false`) is mirrored all the same; a call that threw
    // never is — there is no telling what state it left.
    let rehearsed = config.include_refused && refused_plainly(call);
    if !call.accepted() && !rehearsed {
        // WebCheck refused (or threw): no document was made on the production side, so
        // there is nothing to make on ours.
        let why = call
            .error
            .clone()
            .unwrap_or_else(|| format!("returned {}", call.ret.as_deref().unwrap_or("nothing")));
        return not_mirrored("WEBCHECK_REFUSED", why);
    }
    let Some(xml) = call.args.first().and_then(|a| a.as_deref()) else {
        return not_mirrored("NO_ARGUMENT", "the call has no XML argument");
    };
    let cleaned = clean_xml(xml);
    let doc = match roxmltree::Document::parse(&cleaned) {
        Ok(doc) => doc,
        Err(e) => return not_mirrored("XML_NOT_WELL_FORMED", e.to_string()),
    };

    let is_receipt = call.verb == "FiscalReceipt";
    let top = if is_receipt {
        let root = doc.root_element();
        if !root.tag_name().name().eq_ignore_ascii_case("check") {
            return not_mirrored("UNEXPECTED_ROOT", root.tag_name().name().to_owned());
        }
        root
    } else {
        // `<InputParameters><Parameters attr="…"/></InputParameters>` — names in any case.
        let found = doc
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("parameters"));
        match found {
            Some(node)
                if doc
                    .root_element()
                    .tag_name()
                    .name()
                    .eq_ignore_ascii_case("inputparameters") =>
            {
                node
            }
            _ => return not_mirrored("UNEXPECTED_ROOT", "no InputParameters/Parameters"),
        }
    };

    let Some(production_fn) = attr(top, "fn").map(str::trim).filter(|v| !v.is_empty()) else {
        return not_mirrored("MISSING_FN", "the call names no fiscal number");
    };
    let Some(test_fn) = config.fn_map.get(production_fn) else {
        return not_mirrored("FN_NOT_MAPPED", production_fn.to_owned());
    };
    let key = format!("wcmirror:{}", call.identity());

    match call.verb.as_str() {
        "OpenShift" => {
            let Some(operator) = attr(top, "operatorid")
                .map(str::trim)
                .filter(|v| !v.is_empty())
            else {
                return not_mirrored("MISSING_OPERATOR", "OpenShift names no OperatorID");
            };
            let operator = config.cashier(operator);
            session
                .cashier_by_fn
                .insert(production_fn.to_owned(), operator.clone());
            mirror(
                vec![Step::Post(envelope(
                    test_fn,
                    "SHIFT_OPEN",
                    &key,
                    &operator,
                    &empty_payload(),
                ))],
                Vec::new(),
            )
        }
        "ReportX" => match session.cashier_by_fn.get(production_fn) {
            None => no_shift_seen(production_fn),
            Some(cashier) => mirror(
                vec![Step::Post(envelope(
                    test_fn,
                    "X_REPORT",
                    &key,
                    cashier,
                    &empty_payload(),
                ))],
                Vec::new(),
            ),
        },
        "ReportZ" => {
            let Some(opener) = session.cashier_by_fn.get(production_fn).cloned() else {
                return no_shift_seen(production_fn);
            };
            // 1C names who is closing; WebCheck checks the attribute is there and then signs
            // with the shift's own operator (ClassFiscal.cs:563). The gateway is told the
            // person 1C named, so "somebody else closed the shift" reaches it as it happened.
            // (The session already holds the MAPPED cashier; the one named here is mapped too.)
            let closer = attr(top, "operatorid")
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map_or(opener.clone(), |named| config.cashier(named));
            let mut steps = Vec::new();
            let mut notes = Vec::new();
            if attr(top, "shiftcashinout").map(str::trim) == Some("1") {
                steps.push(Step::ServiceOutAllCash {
                    fiscal_number: test_fn.clone(),
                    cashier_id: closer.clone(),
                    idempotency_key: format!("{key}:cashout"),
                });
            }
            if closer != opener {
                notes.push(
                    "the Z report is closed by a different cashier than opened the shift"
                        .to_owned(),
                );
            }
            steps.push(Step::Post(envelope(
                test_fn,
                "Z_REPORT",
                &key,
                &closer,
                &empty_payload(),
            )));
            session.cashier_by_fn.remove(production_fn);
            mirror(steps, notes)
        }
        "CashInOut" => {
            let Some(cashier) = session.cashier_by_fn.get(production_fn) else {
                return no_shift_seen(production_fn);
            };
            // The direction is which attribute is positive, `sumin` first
            // (StringXML.cs, DealCheck).
            let amount = |name: &str| match attr(top, name).map(str::trim) {
                None | Some("") => Ok(0),
                Some(text) => decimal::kopecks(text),
            };
            let (sum_in, sum_out) = match (amount("sumin"), amount("sumout")) {
                (Ok(i), Ok(o)) => (i, o),
                (Err(e), _) | (_, Err(e)) => return bad_number("CashInOut amount", &e),
            };
            let (command, totals) = if sum_in > 0 {
                (
                    "SERVICE_IN",
                    json!({"sale_kopecks": sum_in, "return_kopecks": 0}),
                )
            } else if sum_out > 0 {
                (
                    "SERVICE_OUT",
                    json!({"sale_kopecks": 0, "return_kopecks": sum_out}),
                )
            } else {
                return not_mirrored("NO_AMOUNT", "neither SumIn nor SumOut is positive");
            };
            let payload = json!({"direction": "SALE", "totals": totals});
            mirror(
                vec![Step::Post(envelope(
                    test_fn, command, &key, cashier, &payload,
                ))],
                Vec::new(),
            )
        }
        "FiscalReceipt" => match session.cashier_by_fn.get(production_fn) {
            None => no_shift_seen(production_fn),
            Some(cashier) => receipt(top, test_fn, &key, cashier, config, session),
        },
        // A cash advance against a card. WebCheck turns the call into a receipt of
        // `operationtype="-8"` itself; the same document reaches `receipt` below when 1C
        // sends that receipt directly.
        "EPZtoCash" => match session.cashier_by_fn.get(production_fn) {
            None => no_shift_seen(production_fn),
            Some(cashier) => cash_advance(
                test_fn,
                &key,
                cashier,
                config,
                attr(top, "paymentid").unwrap_or(""),
                attr(top, "sum").unwrap_or(""),
                slip_of(top),
            ),
        },
        _ => mode_switch(),
    }
}

fn mode_switch() -> Outcome {
    not_mirrored(
        "MODE_SWITCH_NOT_MIRRORED",
        "the gateway decides online/offline by itself",
    )
}

/// WebCheck answered `false` — a refusal, as opposed to an exception or a missing answer.
pub fn refused_plainly(call: &SpoolCall) -> bool {
    call.error.is_none() && call.ret.as_deref() == Some("false")
}

fn mirror(steps: Vec<Step>, notes: Vec<String>) -> Outcome {
    Outcome::Mirror { steps, notes }
}

fn no_shift_seen(production_fn: &str) -> Outcome {
    not_mirrored(
        "NO_SHIFT_SEEN",
        format!("no OpenShift for {production_fn} was seen in the spool before this call"),
    )
}

fn bad_number(what: &str, error: &DecimalError) -> Outcome {
    let code = match error {
        DecimalError::TooPrecise => "TOO_PRECISE",
        _ => "BAD_NUMBER",
    };
    not_mirrored(code, format!("{what}: {error:?}"))
}

fn empty_payload() -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}})
}

/// The gateway's `CanonicalCommand` (`dto.rs`). Every optional field is sent explicitly.
fn envelope(
    fiscal_number: &str,
    command: &str,
    key: &str,
    cashier: &str,
    payload: &Value,
) -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "fiscal_number": fiscal_number,
        "command_type": command,
        "idempotency_key": key,
        "cashier_id": cashier,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    })
}

/// `<check>` → `SELL` / `RETURN`.
fn receipt(
    check: roxmltree::Node<'_, '_>,
    test_fn: &str,
    key: &str,
    cashier: &str,
    config: &Config,
    session: &Session,
) -> Outcome {
    let mut notes = Vec::new();

    // StringXML.cs (Receipt): 0 = sale, 1 = return, ±8 = service receipt, else refused.
    let operation = attr(check, "operationtype").map_or("", str::trim);
    let is_return = match operation {
        "0" => false,
        "1" => true,
        // −8 is a cash advance against a card: one payment (the card form and the sum
        // handed out) and the terminal's requisites; the single good is a fixed label.
        "-8" => {
            let mut paid = elements(check, "payment")
                .filter(|payment| decimal::kopecks(attr(*payment, "sum").unwrap_or("")) != Ok(0));
            let (Some(payment), None) = (paid.next(), paid.next()) else {
                return not_mirrored(
                    "EPZ_MALFORMED",
                    "a cash advance has exactly one payment with a sum",
                );
            };
            return cash_advance(
                test_fn,
                key,
                cashier,
                config,
                attr(payment, "id").unwrap_or(""),
                attr(payment, "sum").unwrap_or(""),
                acquirer_slip(check),
            );
        }
        // +8 is accepted by WebCheck as well, but what document it means is not
        // established — not guessed.
        "8" | "+8" => {
            return not_mirrored(
                "SERVICE_RECEIPT_NOT_MAPPED",
                format!("operationtype {operation} (service receipt) is not translated yet"),
            )
        }
        other => return not_mirrored("OPERATION_TYPE_UNKNOWN", other.to_owned()),
    };
    // A return names the receipt it returns by WebCheck's fiscal number (`idcancel`). The
    // gateway issued that receipt under its OWN number; that is what it must be given
    // (`return_check_number` → DPS `Check.id_cancel`). An original that was never mirrored —
    // sold before the mirror was installed, or too long ago — has no such number: the return
    // then goes without a reference, so the money still leaves the drawer on both sides.
    let mut return_check_number = Value::Null;
    if let Some(original) = attr(check, "idcancel")
        .map(str::trim)
        .filter(|v| is_return && !v.is_empty())
    {
        match session.gateway_fiscal_id(original) {
            Some(gateway) => return_check_number = json!(gateway),
            None => notes.push(
                "the returned receipt was not mirrored: the return is sent without its reference"
                    .to_owned(),
            ),
        }
    }

    let mut goods = Vec::new();
    let mut goods_total: u64 = 0;
    for good in elements(check, "good") {
        let name = attr(good, "name").map_or("", str::trim);
        if name.is_empty() {
            return not_mirrored("BAD_LINE", "a line has no name");
        }
        if attr(good, "avans")
            .is_some_and(|v| !matches!(decimal::kopecks(v), Ok(0) | Err(DecimalError::Empty)))
        {
            return not_mirrored(
                "ADVANCE_LINE_NOT_MAPPED",
                "a line carries an advance (avans)",
            );
        }
        let number = |attribute: &str, default: Option<&str>, milli: bool| {
            let text = attr(good, attribute)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .or(default);
            match text {
                None => Err(DecimalError::Empty),
                Some(t) if milli => decimal::milli(t),
                Some(t) => decimal::kopecks(t),
            }
        };
        // `quantity` defaults to 1 (StringXML.cs, Dereban); `price` and `sum` are required.
        let (quantity_milli, price_kopecks, sum_kopecks) = match (
            number("quantity", Some("1"), true),
            number("price", None, false),
            number("sum", None, false),
        ) {
            (Ok(q), Ok(p), Ok(s)) => (q, p, s),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                return bad_number("quantity / price / sum of a line", &e)
            }
        };

        // Weighed goods: quantity × price is rarely a whole number of kopecks. The line's
        // full price is that product rounded half-up to the kopeck — the same rule the
        // gateway applies to the line it is sent (`convert.rs`, `item_sum_kop`), so
        // "full price − discount" there is exactly the `sum` 1C charged.
        let product = u128::from(quantity_milli) * u128::from(price_kopecks);
        let Ok(full_price) = u64::try_from((product + 500) / 1000) else {
            return not_mirrored("BAD_NUMBER", "quantity × price of a line overflows");
        };
        // WebCheck has no discount attribute: the discount IS the difference between
        // quantity × price and `sum` (StringXML.cs, Discount) — smaller sum = discount,
        // larger = markup.
        let discount = match full_price.cmp(&sum_kopecks) {
            std::cmp::Ordering::Equal => Value::Null,
            std::cmp::Ordering::Greater => json!({
                "direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": full_price - sum_kopecks,
            }),
            std::cmp::Ordering::Less => json!({
                "direction": "MARKUP", "name": "Надбавка", "amount_kopecks": sum_kopecks - full_price,
            }),
        };

        // The gateway's item code is a number and has no fallback (MISSING_ITEM_CODE).
        let code = attr(good, "code").map_or("", str::trim);
        let Ok(article_code) = code.parse::<u64>() else {
            return not_mirrored("NON_NUMERIC_ITEM_CODE", "a line's code is not a number");
        };

        let tax_group = match tax_group(attr(good, "taxrate").unwrap_or("")) {
            Ok(group) => group,
            Err(code) => return not_mirrored(code, "a line's taxrate".to_owned()),
        };

        let optional = |attribute: &str| {
            attr(good, attribute)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map_or(Value::Null, |v| Value::String(v.to_owned()))
        };
        let stamps: Vec<Value> = attr(good, "excisestamp")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| Value::String(v.to_owned()))
            .into_iter()
            .collect();

        goods.push(json!({
            "name": name,
            "uktzed": optional("uktzed"),
            "quantity_milli": quantity_milli,
            "price_kopecks": price_kopecks,
            "tax_group_1": tax_group,
            "tax_group_2": 0,
            "article_code": article_code,
            "discount": discount,
            "excise_stamps": stamps,
            "barcode": optional("barcode"),
        }));
        let Some(total) = goods_total.checked_add(sum_kopecks) else {
            return not_mirrored("BAD_NUMBER", "the receipt total overflows");
        };
        goods_total = total;
    }
    if goods.is_empty() {
        return not_mirrored("BAD_LINE", "the receipt has no lines");
    }

    // What the bank terminal answered. 1C puts it on the receipt as ONE `<l pa pb pc pd pe
    // psnm rrn pf/>` element and WebCheck writes it onto every non-cash payment row
    // (StringXML.cs, `DopTegE`): PA acquirer/merchant, PB terminal, PC kind of operation, PD
    // masked card number, PE authorisation code, PSNM payment system, RRN, PF commission.
    let slip = match acquirer_slip(check) {
        Ok(slip) => slip,
        Err(outcome) => return outcome,
    };
    let mut slip_dropped = false;

    let mut payments = Vec::new();
    for payment in elements(check, "payment") {
        let Ok(id) = attr(payment, "id").map_or("", str::trim).parse::<u32>() else {
            return not_mirrored("BAD_PAYMENT", "a payment's id is not a number");
        };
        let amount = match decimal::kopecks(attr(payment, "sum").unwrap_or("")) {
            Ok(amount) => amount,
            Err(e) => return bad_number("a payment's sum", &e),
        };
        if amount == 0 {
            // 1C lists every payment form and leaves the unused ones at zero.
            continue;
        }
        let Some(kind) = config.pay_map.get(&id) else {
            return not_mirrored("PAYMENT_FORM_NOT_MAPPED", format!("payment form {id}"));
        };
        let mut leg = match form_target(kind) {
            Some(form) => json!({"type": "FORM", "form_index": form, "amount_kopecks": amount}),
            None => json!({"type": kind, "amount_kopecks": amount}),
        };
        if let (Some(slip), false) = (&slip, kind == "CASH") {
            if config.drop_acquirer_slip {
                slip_dropped = true;
            } else {
                let mut slip = slip.clone();
                // The gateway refuses a slip that names another payment form than the one its
                // payment is made with — and its forms are numbered by ITS list (CASH 1,
                // CASHLESS_1..3 = 2..4, `FORM:n` = n), not by WebCheck's ids.
                slip["payment_form_index"] = json!(gateway_payment_form(kind));
                leg["acquirer_slip"] = slip;
            }
        }
        payments.push(leg);
    }
    if slip_dropped {
        notes.push("the card terminal's requisites are not sent (--drop-acquirer-slip)".to_owned());
    }

    let (command, direction, totals) = if is_return {
        (
            "RETURN",
            "RETURN",
            json!({"sale_kopecks": 0, "return_kopecks": goods_total}),
        )
    } else {
        (
            "SELL",
            "SALE",
            json!({"sale_kopecks": goods_total, "return_kopecks": 0}),
        )
    };
    let payload = json!({
        "direction": direction,
        "goods": goods,
        "payments": payments,
        "totals": totals,
    });
    let mut command = envelope(test_fn, command, key, cashier, &payload);
    command["return_check_number"] = return_check_number;
    mirror(vec![Step::Post(command)], notes)
}

/// A cash advance against a card (видача готівки держателю ЕПЗ) → the gateway's
/// `CASH_ADVANCE_EPZ`: no goods, one payment — the card form, the sum handed out and the
/// terminal's requisites (`convert.rs`, `CashAdvanceEpz`).
///
/// `form_id` is WebCheck's payment-form id (`paymentid`; WebCheck refuses one below 2), mapped
/// like any payment; the gateway wants a non-cash form of its own and the requisites.
fn cash_advance(
    test_fn: &str,
    key: &str,
    cashier: &str,
    config: &Config,
    form_id: &str,
    sum: &str,
    slip: Result<Option<Value>, Outcome>,
) -> Outcome {
    let Ok(id) = form_id.trim().parse::<u32>() else {
        return not_mirrored(
            "BAD_PAYMENT",
            "a cash advance's payment form is not a number",
        );
    };
    let amount = match decimal::kopecks(sum) {
        Ok(amount) => amount,
        Err(e) => return bad_number("a cash advance's sum", &e),
    };
    if amount == 0 {
        return not_mirrored("NO_AMOUNT", "a cash advance of nothing");
    }
    let Some(kind) = config.pay_map.get(&id) else {
        return not_mirrored("PAYMENT_FORM_NOT_MAPPED", format!("payment form {id}"));
    };
    let form = gateway_payment_form(kind);
    if form < 2 {
        return not_mirrored(
            "EPZ_ON_CASH_FORM",
            format!(
                "payment form {id} is the gateway's cash form; a cash advance is made from a card"
            ),
        );
    }
    let mut slip = match slip {
        Err(outcome) => return outcome,
        Ok(None) => {
            return not_mirrored(
                "EPZ_NO_TERMINAL_DATA",
                "a cash advance without the terminal's requisites",
            )
        }
        Ok(Some(_)) if config.drop_acquirer_slip => {
            return not_mirrored(
                "EPZ_NO_TERMINAL_DATA",
                "a cash advance cannot be sent without the terminal's requisites (--drop-acquirer-slip)",
            )
        }
        Ok(Some(slip)) => slip,
    };
    slip["payment_form_index"] = json!(form);
    let mut leg = match form_target(kind) {
        Some(form) => json!({"type": "FORM", "form_index": form, "amount_kopecks": amount}),
        None => json!({"type": kind, "amount_kopecks": amount}),
    };
    leg["acquirer_slip"] = slip;
    let payload = json!({
        "direction": "SALE",
        "payments": [leg],
        "totals": {"sale_kopecks": 0, "return_kopecks": 0},
    });
    mirror(
        vec![Step::Post(envelope(
            test_fn,
            "CASH_ADVANCE_EPZ",
            key,
            cashier,
            &payload,
        ))],
        Vec::new(),
    )
}

/// The gateway's number of the payment form a payment type is made with.
fn gateway_payment_form(kind: &str) -> u8 {
    match (form_target(kind), kind) {
        (Some(form), _) => form,
        (None, "CASHLESS_1") => 2,
        (None, "CASHLESS_2") => 3,
        (None, "CASHLESS_3") => 4,
        (None, _) => 1,
    }
}

/// The gateway payment form a `--pay-map` target of the shape `FORM:n` names (n = 1..99) —
/// the way to reach a form beyond the four every register has. `None` for anything else.
pub fn form_target(kind: &str) -> Option<u8> {
    let digits = kind.strip_prefix("FORM:")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let form = digits.parse::<u8>().ok()?;
    (1..=99).contains(&form).then_some(form)
}

/// The card terminal's requisites of a receipt, as the gateway's `AcquirerSlip` (`dto.rs`) —
/// or `None` when the receipt carries none. The correspondence is the one the gateway already
/// uses for a cash advance (`convert.rs`, `CashAdvanceEpz`), taken from WebCheck itself.
/// `payment_form_index` is filled per payment by the caller.
fn acquirer_slip(check: roxmltree::Node<'_, '_>) -> Result<Option<Value>, Outcome> {
    elements(check, "l")
        .find_map(|element| slip_of(element).transpose())
        .transpose()
}

/// The terminal's requisites carried as attributes of `element` (`pa pb pc pd pe pf psnm rrn`)
/// — a receipt's `<l>`, or the parameters of `EPZtoCash`. `None` when every requisite is blank.
fn slip_of(element: roxmltree::Node<'_, '_>) -> Result<Option<Value>, Outcome> {
    if !["pa", "pb", "pc", "pd", "pe", "psnm", "rrn"]
        .iter()
        .any(|name| attr(element, name).is_some_and(|v| !v.trim().is_empty()))
    {
        return Ok(None);
    }
    let text = |name: &str| attr(element, name).map_or("", str::trim).to_owned();
    let fee = match attr(element, "pf").map(str::trim) {
        None | Some("") => 0,
        Some(amount) => {
            decimal::kopecks(amount).map_err(|e| bad_number("the terminal commission (pf)", &e))?
        }
    };
    Ok(Some(json!({
        "payment_form_index": 0,
        "merchant_id": text("pa"),
        "terminal_id": text("pb"),
        "operation_type": text("pc"),
        "pan": text("pd"),
        "approval_code": text("pe"),
        "payment_system": text("psnm"),
        "transaction_code": text("rrn"),
        "fee_kopecks": fee,
        "cashier_signature_placeholder": false,
        "cardholder_signature_placeholder": false,
    })))
}

/// WebCheck's tax letter or number → its tax-group number (`Directorys.cs`, `ABCtoNUM`):
/// А=1 Б=2 В=3 ГА=4 ГБ=5 ДА=6 Е=8 Ж=9 З=10 К=11 Л=12, with Latin aliases. ДБ (7) is absent on
/// purpose: WebCheck itself refuses it (errCode 76), so here it is simply unknown.
///
/// The number is what the gateway receives as `tax_group_1`; the register's tax table on the
/// gateway side (`admin` tax mapping) decides what rate it means there.
pub(crate) fn tax_group(text: &str) -> Result<u8, &'static str> {
    let text = text.trim().to_lowercase();
    let number = if let Ok(number) = text.parse::<u8>() {
        number
    } else {
        match text.as_str() {
            "а" | "a" => 1,
            "б" | "b" => 2,
            "в" | "v" | "w" => 3,
            "га" | "ga" => 4,
            "гб" | "gb" => 5,
            "да" | "da" => 6,
            "е" | "ё" | "e" => 8,
            "ж" | "j" => 9,
            "з" | "z" => 10,
            "к" | "k" => 11,
            "л" | "l" => 12,
            _ => 0,
        }
    };
    match number {
        // 4–6 are ГА / ГБ / ДА, VAT combined with excise. The gateway's tax table carries each
        // as ONE group with both rates, so the number alone is enough — driven live on
        // 2026-12-07: sales with groups 4, 5 and 6, an excise stamp and a UKTZED code were
        // accepted by the DPS demo server. 7 (ДБ) is refused by WebCheck itself.
        1..=6 | 8..=12 => Ok(number),
        _ => Err("TAX_GROUP_UNKNOWN"),
    }
}

/// An attribute by name, ignoring case (WebCheck lower-cases names before reading them).
pub(crate) fn attr<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name().eq_ignore_ascii_case(name))
        .map(|a| a.value())
}

/// Every element with this name under `node`, at any depth, ignoring case
/// (WebCheck uses `GetElementsByTagName` after lower-casing the tags).
pub(crate) fn elements<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    name: &'static str,
) -> impl Iterator<Item = roxmltree::Node<'a, 'input>> {
    node.descendants()
        .filter(move |n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(name))
}

/// The two pre-parse repairs WebCheck itself makes that a strict XML parser needs:
/// its two non-standard entities (`All.cs`, `ReplacingAMP`), and tag names that differ only in
/// case between the opening and the closing tag (`StringXML.cs`, `TegXml` lower-cases tags).
pub(crate) fn clean_xml(xml: &str) -> String {
    let xml = xml.trim().replace("&period;", ".").replace("&frasl;", "⁄");
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml.as_str();
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..=at]);
        rest = &rest[at + 1..];
        if let Some(stripped) = rest.strip_prefix('/') {
            out.push('/');
            rest = stripped;
        }
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        out.push_str(&rest[..end].to_ascii_lowercase());
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}
