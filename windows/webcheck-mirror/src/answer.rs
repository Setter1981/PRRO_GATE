//! The answering entrance, its pure half: what 1C reads back from a call of WebCheck's
//! equipment add-in when the call is answered from the gateway and WebCheck is not there.
//!
//! No I/O here. [`plan`] turns a call into the one gateway command it stands for (or a refusal
//! the cashier reads), [`reply`] turns what the gateway answered into the add-in's reply. Who
//! asks the gateway, and what happens when the outcome is not known, is `answer_service`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::build_info;
use crate::decimal::{self, DecimalError};
use crate::reconcile::{parse_z, Unit};
use crate::server;
use crate::spool::SpoolCall;
use crate::translate::{
    attr, clean_xml, elements, is_cash_advance, translate, Config, Outcome, Session, Step,
};

// ── the interface ───────────────────────────────────────────────────────────

/// One method of the add-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Method {
    pub number: u32,
    pub english: &'static str,
    pub russian: &'static str,
    /// How many parameters it takes.
    pub params: usize,
}

const fn method(
    number: u32,
    english: &'static str,
    russian: &'static str,
    params: usize,
) -> Method {
    Method {
        number,
        english,
        russian,
        params,
    }
}

/// The add-in's methods. The same table is `tests/fixtures/addin_methods.tsv`, which the tests
/// of this crate and of the C# class (`windows/webcheck-tee`) both compare theirs with.
pub const METHODS: [Method; 19] = [
    method(0, "SetParameter", "УстановитьПараметр", 2),
    method(1, "GetParameters", "ПолучитьПараметры", 1),
    method(2, "Open", "Подключить", 1),
    method(3, "GetLastError", "ПолучитьОшибку", 1),
    method(4, "Close", "Отключить", 1),
    method(5, "OpenShift", "ОткрытьСмену", 5),
    method(6, "CloseShift", "ЗакрытьСмену", 5),
    method(7, "CashInOutcome", "НапечататьЧекВнесенияВыемки", 3),
    method(8, "GetDescription", "ПолучитьОписание", 7),
    method(
        9,
        "GetAdditionalActions",
        "ПолучитьДополнительныеДействия",
        1,
    ),
    method(10, "GetVersion", "ПолучитьНомерВерсии", 0),
    method(11, "DeviceTest", "ТестУстройства", 2),
    method(12, "GetDataKKT", "ПолучитьПараметрыККТ", 2),
    method(13, "GetCurrentStatus", "ПолучитьТекущееСостояние", 5),
    method(14, "ProcessCheck", "СформироватьЧек", 7),
    method(
        15,
        "DoAdditionalAction",
        "ВыполнитьДополнительноеДействие",
        1,
    ),
    method(16, "PrintByCheckFn", "ПечатьЧека", 1),
    method(17, "GetLineLength", "ПолучитьШиринуСтроки", 2),
    method(18, "PrintXReport", "НапечататьОтчетБезГашения", 2),
];

/// The methods' numbers, by name.
pub mod number {
    pub const SET_PARAMETER: u32 = 0;
    pub const GET_PARAMETERS: u32 = 1;
    pub const OPEN: u32 = 2;
    pub const GET_LAST_ERROR: u32 = 3;
    pub const CLOSE: u32 = 4;
    pub const OPEN_SHIFT: u32 = 5;
    pub const CLOSE_SHIFT: u32 = 6;
    pub const CASH_IN_OUT: u32 = 7;
    pub const GET_DESCRIPTION: u32 = 8;
    pub const GET_ADDITIONAL_ACTIONS: u32 = 9;
    pub const GET_VERSION: u32 = 10;
    pub const DEVICE_TEST: u32 = 11;
    pub const GET_DATA_KKT: u32 = 12;
    pub const GET_CURRENT_STATUS: u32 = 13;
    pub const PROCESS_CHECK: u32 = 14;
    pub const DO_ADDITIONAL_ACTION: u32 = 15;
    pub const PRINT_BY_CHECK_FN: u32 = 16;
    pub const GET_LINE_LENGTH: u32 = 17;
    pub const PRINT_X_REPORT: u32 = 18;
}

const SETTINGS_XML: &str = "<Settings><Page Caption='Параметри'><Group Caption='Параметри підключення'><Parameter Name='FN' Caption='ФН' TypeValue='String'/></Group></Page></Settings>";
const ACTIONS_XML: &str = "<?xml version='1.0' encoding='UTF-8' ?><Actions></Actions>";
const DATA_KKT_XML: &str = "<?xml version='1.0' encoding='UTF-8'?><OutputParameters><Parameters KKTSerialNumber='0' Fiscal='True' FNSerialNumber='0' /></OutputParameters>";
const OPEN_SHIFT_XML: &str = "<OutputParameters><Parameters UrgentReplacementFN='false' MemoryOverflowFN='false' ResourcesExhaustionFN='false' OFDtimeout='false' /></OutputParameters>";
/// The line width told when the gateway tells none.
const DEFAULT_WIDTH: u32 = 32;

/// `GetDescription`'s strings: ours, not WebCheck's.
const PRODUCT_NAME: &str = "ПРРО-шлюз";
const PRODUCT_DESCRIPTION: &str = "Каса ПРРО: чеки фіскалізує локальний шлюз";

// ── errors ──────────────────────────────────────────────────────────────────

/// An error as `GetLastError` tells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    pub code: i64,
    pub text: String,
}

/// The error numbers with a meaning of their own; everything else is [`error::OTHER`].
pub mod error {
    pub const OTHER: i64 = 1;
    /// Another register than the connected one.
    pub const OTHER_REGISTER: i64 = 2;
    pub const NO_CONNECTION: i64 = 4;
    pub const NO_OPEN_SHIFT: i64 = 8;
    pub const NO_SUCH_ACTION: i64 = 23;
    pub const SHIFT_ALREADY_OPEN: i64 = 1006;
}

/// The outcome of the document this call sent is not known.
pub const UNKNOWN_OUTCOME: &str =
    "Результат невідомий: документ ще обробляється. Не повторюйте чек, зачекайте";
/// An earlier document of the register is still without an outcome; nothing was sent.
pub const PREVIOUS_IN_PROGRESS: &str = "Попередній документ ще обробляється";
pub const NO_ANSWER: &str = "Шлюз не відповідає";

impl Fault {
    pub fn new(code: i64, text: impl Into<String>) -> Self {
        Self {
            code,
            text: text.into(),
        }
    }

    /// The gateway cannot be asked, or did not answer.
    pub fn no_answer() -> Self {
        Self::new(error::NO_CONNECTION, NO_ANSWER)
    }

    /// The gateway's refusal: its own message and code.
    pub fn of_gateway(error_code: &str, error_message: &str) -> Self {
        let number = match error_code {
            "NO_OPEN_SHIFT" => error::NO_OPEN_SHIFT,
            "SHIFT_ALREADY_OPEN" | "SHIFT_OPEN_PENDING_DRAIN" => error::SHIFT_ALREADY_OPEN,
            "FN_MISMATCH" | "FN_FORBIDDEN" => error::OTHER_REGISTER,
            "GATEWAY_UPDATING" | "GATEWAY_STARTING" => error::NO_CONNECTION,
            _ => error::OTHER,
        };
        Self::new(number, format!("{} ({error_code})", error_message.trim()))
    }

    /// A call this program cannot turn into a gateway command (the translation's codes).
    pub fn of_translation(code: &str, detail: &str) -> Self {
        let digits: String = detail.chars().filter(char::is_ascii_digit).collect();
        let fact = match code {
            "ADVANCE_LINE_NOT_MAPPED" => "Рядок з авансом не підтримується",
            "PAYMENT_FORM_NOT_MAPPED" => {
                return Self::new(
                    error::OTHER,
                    format!("Форму оплати {digits} не налаштовано ({code})"),
                )
            }
            "FN_NOT_MAPPED" => "Фіскальний номер не налаштовано на цьому комп'ютері",
            "SERVICE_RECEIPT_NOT_MAPPED" => "Службовий чек цього виду не підтримується",
            "OPERATION_TYPE_UNKNOWN" => "Невідомий вид чека",
            "TOO_PRECISE" => "Сума або кількість має зайві знаки після коми",
            "BAD_NUMBER" => "Ціна, кількість або сума не є числом",
            "BAD_LINE" => "Чек без рядків або рядок без назви",
            "BAD_PAYMENT" => "Форма оплати не є числом",
            "TAX_GROUP_UNKNOWN" => "Невідома податкова група рядка",
            "SERVER_TAX_RATE_UNMAPPED" => "Невідома ставка податку рядка",
            "EPZ_ON_CASH_FORM" => "Видача коштів можлива лише з картки",
            "EPZ_NO_TERMINAL_DATA" => "Видача коштів без реквізитів термінала",
            "EPZ_MALFORMED" => "Видача коштів має рівно одну оплату",
            "XML_NOT_WELL_FORMED" => "Дані виклику не читаються",
            "UNEXPECTED_ROOT" => "Дані виклику невідомого формату",
            "MISSING_FN" => "Фіскальний номер не задано",
            "MISSING_OPERATOR" => "Касира не вказано",
            "CASHIER_UNKNOWN" => "Касир зміни невідомий",
            "NO_ARGUMENT" => "Виклик без даних",
            "NO_AMOUNT" => "Сума дорівнює нулю",
            "NON_NUMERIC_ITEM_CODE" => "Код товару не є числом",
            _ => "Цей виклик не підтримується",
        };
        Self::new(error::OTHER, format!("{fact} ({code})"))
    }
}

// ── a call → the gateway's command ──────────────────────────────────────────

/// A call that may stand for a gateway command, and what is known around it.
#[derive(Debug, Clone, Copy)]
pub struct Asked<'a> {
    pub method: u32,
    pub params: &'a [Value],
    /// The session's register, as 1C names it.
    pub register: &'a str,
    /// The cashier of the register's open shift as the gateway was told it, if this program
    /// knows one.
    pub shift_cashier: Option<&'a str>,
    /// The idempotency key of the document.
    pub key: &'a str,
}

/// The gateway command of a document call or of the X report.
pub fn plan(asked: &Asked<'_>, config: &Config) -> Result<Value, Fault> {
    let refused = |code: &str, detail: &str| Fault::of_translation(code, detail);
    let xml_at = |index: usize| text_at(asked.params, index).filter(|xml| !xml.trim().is_empty());
    let xml = match asked.method {
        number::OPEN_SHIFT | number::CASH_IN_OUT | number::CLOSE_SHIFT => xml_at(1),
        number::PROCESS_CHECK => xml_at(2),
        _ => None,
    };
    let named = xml.as_deref().and_then(named_cashier);
    // As the gateway knows him: the one the call names, else the shift's.
    let cashier = named
        .as_deref()
        .map(|cashier| config.cashier(cashier))
        .or_else(|| asked.shift_cashier.map(str::to_owned));

    let (verb, document) = match asked.method {
        number::OPEN_SHIFT => {
            let xml = xml.ok_or_else(|| refused("NO_ARGUMENT", ""))?;
            if roxmltree::Document::parse(&clean_xml(&xml)).is_err() {
                return Err(refused("XML_NOT_WELL_FORMED", ""));
            }
            let operator = named.unwrap_or_default();
            let attributes = [("OperatorID", operator)];
            ("OpenShift", parameters(asked.register, &attributes))
        }
        number::CLOSE_SHIFT => ("ReportZ", parameters(asked.register, &[])),
        number::CASH_IN_OUT => {
            let (attribute, amount) = signed_amount(asked.params.get(2))?;
            (
                "CashInOut",
                parameters(asked.register, &[(attribute, amount)]),
            )
        }
        number::PROCESS_CHECK => {
            let xml = xml.ok_or_else(|| refused("NO_ARGUMENT", ""))?;
            receipt_document(&xml, asked.register, config)?
        }
        number::PRINT_X_REPORT => ("ReportX", parameters(asked.register, &[])),
        _ => return Err(refused("METHOD_MAKES_NO_DOCUMENT", "")),
    };

    let mut session = Session::default();
    if asked.method != number::OPEN_SHIFT {
        // The X report alone goes without a cashier: it signs nothing.
        if cashier.is_none() && asked.method != number::PRINT_X_REPORT {
            return Err(refused("CASHIER_UNKNOWN", ""));
        }
        session.cashier_by_fn.insert(
            asked.register.to_owned(),
            cashier.clone().unwrap_or_default(),
        );
    }
    let call = SpoolCall {
        v: crate::spool::FORMAT_VERSION,
        ts: String::new(),
        pid: 0,
        n: 0,
        verb: verb.to_owned(),
        args: vec![Some(document)],
        out: None,
        ret: Some("true".to_owned()),
        error: None,
        elapsed_ms: 0,
    };
    let mut command = match translate(&call, config, &mut session) {
        Outcome::Mirror { mut steps, .. } if steps.len() == 1 => match steps.remove(0) {
            Step::Post(command) => command,
            Step::ServiceOutAllCash { .. } => return Err(refused("NOT_ONE_COMMAND", "")),
        },
        Outcome::NotMirrored { code, detail } => return Err(refused(code, &detail)),
        _ => return Err(refused("NOT_ONE_COMMAND", "")),
    };
    command["idempotency_key"] = json!(asked.key);
    if command["cashier_id"] == json!("") {
        command["cashier_id"] = Value::Null;
    }
    Ok(command)
}

/// Do two commands ask for the same document? Everything but the key.
pub fn same_document(one: &Value, other: &Value) -> bool {
    let bare = |command: &Value| {
        let mut command = command.clone();
        command["idempotency_key"] = Value::Null;
        command
    };
    bare(one) == bare(other)
}

/// The register a `SetParameter` call sets, when that is the parameter it sets.
pub fn register_set(params: &[Value]) -> Option<String> {
    let name = text_at(params, 0)?.trim().to_lowercase();
    matches!(name.as_str(), "fn" | "фн").then(|| {
        text_at(params, 1)
            .map(|value| value.trim().to_owned())
            .unwrap_or_default()
    })
}

/// Does a `SetParameter` call set the cashier key's file or its password? The C# class never
/// sends one; should another caller, it is answered as the class answers it and kept nowhere.
fn sets_a_secret(params: &[Value]) -> bool {
    text_at(params, 0).is_some_and(|name| {
        let name = name.to_lowercase();
        name.contains("pass") || name.contains("path")
    })
}

/// Does the call want its document on paper, where paper is printed at all? Every one but the
/// shift's opening, and a receipt 1C calls electronic.
pub fn wants_paper(method: u32, params: &[Value]) -> bool {
    match method {
        number::PROCESS_CHECK => !match params.get(1) {
            Some(Value::Bool(electronic)) => *electronic,
            Some(value) => text_of(value).is_some_and(|text| {
                matches!(
                    text.trim().to_lowercase().as_str(),
                    "true" | "1" | "истина" | "істина"
                )
            }),
            None => false,
        },
        number::CLOSE_SHIFT | number::CASH_IN_OUT | number::PRINT_X_REPORT => true,
        _ => false,
    }
}

/// The fiscal number `PrintByCheckFn` names: its parameter is that number, or an XML with
/// exactly one attribute or text that could be one. What a real 1C sends here is not known;
/// anything less certain is nobody's receipt.
pub fn receipt_number(params: &[Value]) -> Option<String> {
    let is_number = |text: &str| {
        (1..=64).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.+/=".contains(&b))
    };
    let given = text_at(params, 0)?;
    let given = given.trim();
    if !given.contains('<') {
        return is_number(given).then(|| given.to_owned());
    }
    let cleaned = clean_xml(given);
    let doc = roxmltree::Document::parse(&cleaned).ok()?;
    let mut found: Vec<&str> = doc
        .descendants()
        .flat_map(|node| {
            let text = node.is_text().then(|| node.text()).flatten();
            node.attributes().map(|a| a.value()).chain(text)
        })
        .map(str::trim)
        .filter(|text| is_number(text))
        .collect();
    let one = found.pop()?;
    found.is_empty().then(|| one.to_owned())
}

/// `ProcessCheck`'s parameter 2 as the document the translation reads, and its verb.
fn receipt_document(
    xml: &str,
    register: &str,
    config: &Config,
) -> Result<(&'static str, String), Fault> {
    match server::check_document(xml, Some(register), &config.advance_forms) {
        Err((code, detail)) => Err(Fault::of_translation(code, &detail)),
        Ok(Some(check)) => Ok(("FiscalReceipt", check)),
        Ok(None) if is_cash_advance(xml) => {
            let cleaned = clean_xml(xml);
            let doc = roxmltree::Document::parse(&cleaned)
                .map_err(|_| Fault::of_translation("XML_NOT_WELL_FORMED", ""))?;
            let from = elements(doc.root_element(), "parameters")
                .next()
                .ok_or_else(|| Fault::of_translation("UNEXPECTED_ROOT", ""))?;
            let attributes: Vec<(&str, String)> = [
                "paymentid",
                "sum",
                "pa",
                "pb",
                "pc",
                "pd",
                "pe",
                "pf",
                "psnm",
                "rrn",
            ]
            .into_iter()
            .filter_map(|name| Some((name, attr(from, name)?.to_owned())))
            .collect();
            Ok(("EPZtoCash", parameters(register, &attributes)))
        }
        Ok(None) => {
            let code = if roxmltree::Document::parse(&clean_xml(xml)).is_err() {
                "XML_NOT_WELL_FORMED"
            } else {
                "UNEXPECTED_ROOT"
            };
            Err(Fault::of_translation(code, ""))
        }
    }
}

/// The cashier's tax number a call names (`CashierVATIN` of its parameters).
fn named_cashier(xml: &str) -> Option<String> {
    let cleaned = clean_xml(xml);
    let doc = roxmltree::Document::parse(&cleaned).ok()?;
    let found = elements(doc.root_element(), "parameters")
        .filter_map(|node| attr(node, "cashiervatin"))
        .map(str::trim)
        .find(|v| !v.is_empty())
        .map(str::to_owned);
    found
}

/// `<InputParameters><Parameters FN="…" …/></InputParameters>` — WebCheck's own form of a call.
fn parameters(register: &str, attributes: &[(&str, String)]) -> String {
    let mut xml = format!(
        "<InputParameters><Parameters FN=\"{}\"",
        server::escaped(register)
    );
    for (name, value) in attributes {
        xml.push_str(&format!(" {name}=\"{}\"", server::escaped(value)));
    }
    xml.push_str("/></InputParameters>");
    xml
}

/// `CashInOutcome`'s amount: above zero is a deposit, below a withdrawal. 1C sends a number
/// (binary, so read to the nearest kopeck when it is one but for the binary tail) or a text.
fn signed_amount(value: Option<&Value>) -> Result<(&'static str, String), Fault> {
    let text = match value {
        Some(Value::Number(number)) if number.is_f64() => {
            let amount = number.as_f64().unwrap_or(0.0);
            let kopecks = amount * 100.0;
            if (kopecks - kopecks.round()).abs() > 1e-4 {
                return Err(Fault::of_translation("TOO_PRECISE", ""));
            }
            format!("{:.2}", kopecks.round() / 100.0)
        }
        Some(value) => text_of(value).unwrap_or_default(),
        None => String::new(),
    };
    let text = text.trim();
    let (attribute, digits) = match text.strip_prefix('-') {
        Some(rest) => ("SumOut", rest),
        None => ("SumIn", text),
    };
    match decimal::kopecks(digits) {
        Ok(0) | Err(DecimalError::Empty) => Err(Fault::of_translation("NO_AMOUNT", "")),
        Ok(_) => Ok((attribute, digits.to_owned())),
        Err(DecimalError::TooPrecise) => Err(Fault::of_translation("TOO_PRECISE", "")),
        Err(_) => Err(Fault::of_translation("BAD_NUMBER", "")),
    }
}

// ── what the gateway answered ───────────────────────────────────────────────

/// A document the gateway issued, or the X report it gave.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    /// The gateway's own id of it; the X report has none.
    #[serde(default)]
    pub document_id: String,
    /// Empty when the gateway gave none.
    #[serde(default)]
    pub fiscal_id: String,
    #[serde(default)]
    pub check_link: String,
    /// A Z's receipts, sales and returns together.
    #[serde(default)]
    pub receipts: u64,
    #[serde(default)]
    pub z_number: Option<u64>,
}

impl Document {
    /// From the body of an accepting answer (asked with `?print=1`).
    pub fn of_answer(body: &Value) -> Self {
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let z = body["report_xml"]
            .as_str()
            .and_then(|xml| parse_z(xml, Unit::Kopecks).ok());
        Self {
            document_id: text(&body["document_id"]).unwrap_or_default(),
            fiscal_id: text(&body["fiscal_id"])
                .or_else(|| text(&body["print"]["fiscal_id"]))
                .unwrap_or_default(),
            check_link: text(&body["print"]["check_link"]).unwrap_or_default(),
            receipts: z.as_ref().map_or(0, |z| z.sales + z.returns),
            z_number: z.and_then(|z| z.z_number),
        }
    }
}

/// What the reply needs of `GET /v1/status/<fn>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub node_mode: String,
    pub shift_state: String,
    pub next_local_number: i64,
    pub next_z_report_number: i64,
    pub offline_backlog: i64,
}

impl Status {
    pub fn of_answer(body: &Value) -> Option<Self> {
        Some(Self {
            node_mode: body["node_mode"].as_str()?.to_owned(),
            shift_state: body["shift_state"].as_str()?.to_owned(),
            next_local_number: body["next_local_number"].as_i64()?,
            next_z_report_number: body["next_z_report_number"].as_i64()?,
            offline_backlog: body["offline_backlog"].as_i64().unwrap_or(0),
        })
    }

    /// A shift documents can be made in. One closed offline and not yet delivered is not.
    pub fn shift_is_open(&self) -> bool {
        matches!(
            self.shift_state.as_str(),
            "OPENED" | "OPENED_LOCAL_PENDING_DRAIN" | "CLOSING"
        )
    }

    /// The open shift's number (its Z will carry it), 0 when none is open.
    fn shift_number(&self) -> i64 {
        if self.shift_is_open() {
            self.next_z_report_number
        } else {
            0
        }
    }

    /// The local number of the register's last document.
    fn check_number(&self) -> i64 {
        (self.next_local_number - 1).max(0)
    }
}

/// What the gateway said to the command of a call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GatewayAnswer {
    /// It was not asked, or only for reading.
    #[default]
    None,
    Issued(Document),
    /// Refused — by the gateway, by this program before it, or the outcome is not known.
    Refused(Fault),
}

/// Everything the gateway told for one call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    pub answer: GatewayAnswer,
    /// `None`: not asked, or it did not answer 200.
    pub status: Option<Status>,
    /// The register's paper width, when the gateway tells it.
    pub width: Option<u32>,
}

/// What is remembered of the add-in object the call came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionView {
    /// The register `SetParameter` set.
    pub register: Option<String>,
    /// The last call's error — only [`number::GET_LAST_ERROR`] reads it.
    pub last_error: Option<Fault>,
}

// ── the reply ───────────────────────────────────────────────────────────────

/// The add-in's answer to one call.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub ret: Value,
    /// The parameters after the call, as many as came.
    pub params: Vec<Value>,
    pub error: Option<Fault>,
}

impl Reply {
    fn done(ret: impl Into<Value>, params: &[Value], out: Vec<(usize, Value)>) -> Self {
        let mut params = params.to_vec();
        for (index, value) in out {
            // A caller that gave fewer parameters gets no more back.
            if let Some(slot) = params.get_mut(index) {
                *slot = value;
            }
        }
        Self {
            ret: ret.into(),
            params,
            error: None,
        }
    }

    /// `false`, the parameters as they came.
    fn failed(params: &[Value], fault: Fault) -> Self {
        Self {
            ret: json!(false),
            params: params.to_vec(),
            error: Some(fault),
        }
    }
}

/// The reply 1C reads: the method, its parameters, the session, what the gateway said.
pub fn reply(method: u32, params: &[Value], session: &SessionView, seen: &Seen) -> Reply {
    let register = json!(session.register.clone().unwrap_or_default());
    let status = seen.status.clone().unwrap_or_default();
    let refusal = || match &seen.answer {
        GatewayAnswer::Refused(fault) => fault.clone(),
        _ => Fault::no_answer(),
    };
    let done = |out: Vec<(usize, Value)>| Reply::done(true, params, out);
    match method {
        number::SET_PARAMETER => {
            if register_set(params).is_some() || sets_a_secret(params) {
                done(Vec::new())
            } else {
                Reply::failed(
                    params,
                    Fault::new(error::OTHER, "Невідомий параметр (UNKNOWN_PARAMETER)"),
                )
            }
        }
        number::GET_PARAMETERS => done(vec![(0, json!(SETTINGS_XML))]),
        number::GET_LAST_ERROR => {
            let last = session.last_error.clone().unwrap_or(Fault::new(0, ""));
            Reply::done(last.code, params, vec![(0, json!(last.text))])
        }
        number::CLOSE => done(vec![(0, register)]),
        number::GET_DESCRIPTION => done(vec![
            (0, json!(PRODUCT_NAME)),
            (
                1,
                json!(format!("{PRODUCT_DESCRIPTION}, {}", build_info::VERSION)),
            ),
            (2, json!("ККТ")),
            (3, json!(2005)),
            (4, json!(false)),
            (5, json!(false)),
            (6, json!("")),
        ]),
        number::GET_ADDITIONAL_ACTIONS => done(vec![(0, json!(ACTIONS_XML))]),
        number::GET_VERSION => Reply::done(build_info::VERSION, params, Vec::new()),
        number::GET_DATA_KKT => done(vec![(0, register), (1, json!(DATA_KKT_XML))]),
        number::DO_ADDITIONAL_ACTION => Reply::failed(
            params,
            Fault::new(error::NO_SUCH_ACTION, "Такої дії немає"),
        ),
        number::PRINT_BY_CHECK_FN => match &seen.answer {
            GatewayAnswer::Issued(_) => done(Vec::new()),
            GatewayAnswer::Refused(fault) => Reply::failed(params, fault.clone()),
            GatewayAnswer::None => Reply::failed(
                params,
                Fault::new(error::OTHER, "Друк не увімкнено (PRINTING_OFF)"),
            ),
        },

        // Reads: the gateway's status is the answer.
        number::OPEN if seen.status.is_some() => done(vec![(0, register)]),
        number::DEVICE_TEST if seen.status.is_some() => done(vec![
            (0, json!("Ok")),
            (
                1,
                json!(format!(
                    "ФН {}, режим {}, зміна {}",
                    session.register.as_deref().unwrap_or(""),
                    status.node_mode,
                    status.shift_state
                )),
            ),
        ]),
        number::DEVICE_TEST => {
            let fault = refusal();
            let mut reply = Reply::done(false, params, vec![(0, json!(fault.text))]);
            reply.error = Some(fault);
            reply
        }
        number::GET_CURRENT_STATUS if seen.status.is_some() => done(vec![
            (0, register),
            (1, json!(status.check_number())),
            (2, json!(status.shift_number())),
            (3, json!(if status.shift_is_open() { 2 } else { 1 })),
            (
                4,
                json!(format!(
                    "<?xml version='1.0' encoding='UTF-8'?><StatusParameters><Parameters BacklogDocumentsCounter='{}' /></StatusParameters>",
                    status.offline_backlog
                )),
            ),
        ]),
        // The width is a hint for laying a text out: a gateway that cannot tell it now is no
        // reason to refuse.
        number::GET_LINE_LENGTH if session.register.is_some() => done(vec![
            (0, register),
            (1, json!(seen.width.unwrap_or(DEFAULT_WIDTH))),
        ]),

        // Documents and the X report.
        number::OPEN_SHIFT
        | number::CLOSE_SHIFT
        | number::CASH_IN_OUT
        | number::PROCESS_CHECK
        | number::PRINT_X_REPORT => match &seen.answer {
            GatewayAnswer::Issued(document) => {
                done(document_parameters(method, &register, document, &status))
            }
            _ => Reply::failed(params, refusal()),
        },
        _ if METHODS.iter().any(|m| m.number == method) => Reply::failed(params, refusal()),
        _ => Reply::failed(
            params,
            Fault::new(error::OTHER, "Невідомий метод (UNKNOWN_METHOD)"),
        ),
    }
}

/// The by-ref parameters of an issued document.
fn document_parameters(
    method: u32,
    register: &Value,
    document: &Document,
    status: &Status,
) -> Vec<(usize, Value)> {
    let fiscal_id = json!(document.fiscal_id);
    match method {
        number::OPEN_SHIFT => vec![
            (0, register.clone()),
            (2, json!(OPEN_SHIFT_XML)),
            (3, json!(status.shift_number())),
            (4, fiscal_id),
        ],
        number::CLOSE_SHIFT => {
            let closed = document
                .z_number
                .and_then(|z| i64::try_from(z).ok())
                .unwrap_or((status.next_z_report_number - 1).max(0));
            vec![
                (0, register.clone()),
                (
                    2,
                    json!(format!(
                        "<?xml version='1.0' encoding='UTF-8'?><OutputParameters><Parameters NumberOfChecks='{}' NumberOfDocuments='0' BacklogDocumentsCounter='{}' /></OutputParameters>",
                        document.receipts, status.offline_backlog
                    )),
                ),
                (3, json!(closed)),
                (4, fiscal_id),
            ]
        }
        number::PROCESS_CHECK => vec![
            (0, register.clone()),
            (1, json!(false)),
            (3, json!(status.check_number())),
            (4, json!(status.shift_number())),
            (5, fiscal_id),
            (6, json!(document.check_link)),
        ],
        // CashInOutcome and the X report leave their parameters as they came.
        _ => Vec::new(),
    }
}

// ── parameters as text, and the masking rule ────────────────────────────────

/// A parameter as text; `None` for `null` (and for what no parameter is).
pub fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

pub fn text_at(params: &[Value], index: usize) -> Option<String> {
    params.get(index).and_then(text_of)
}

/// What a secret is replaced with in the journal.
pub const REDACTED: &str = "***";

/// The parameters of a call as the journal keeps them: the tee's masking rule
/// (`windows/webcheck-tee/src/SpoolLine.cs`) — the value of every attribute and element whose
/// name contains `pass`, and the parameter after a short one that names a password. Of a
/// `SetParameter` nothing but the register's number is kept.
pub fn redacted(method: u32, params: &[Value]) -> Vec<Option<String>> {
    let mut texts: Vec<Option<String>> = params
        .iter()
        .map(|value| text_of(value).map(|text| redacted_text(&text)))
        .collect();
    let not_the_register = method == number::SET_PARAMETER && register_set(params).is_none();
    for index in 1..texts.len() {
        let names_a_secret = texts[index - 1].as_deref().is_some_and(|name| {
            let name = name.to_lowercase();
            name.chars().count() <= 64
                && !name.contains('<')
                && (name.contains("pass") || name.contains("парол"))
        });
        if (names_a_secret || not_the_register) && texts[index].is_some() {
            texts[index] = Some(REDACTED.to_owned());
        }
    }
    texts
}

/// `text` without the values of the attributes and elements whose name contains `pass`.
pub fn redacted_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let in_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '-');
    let skip_spaces = |mut at: usize| {
        while chars.get(at).is_some_and(|c| c.is_whitespace()) {
            at += 1;
        }
        at
    };
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        if !in_name(chars[at]) {
            out.push(chars[at]);
            at += 1;
            continue;
        }
        let start = at;
        while at < chars.len() && in_name(chars[at]) {
            at += 1;
        }
        let name: String = chars[start..at].iter().collect();
        out.push_str(&name);
        if !name.to_ascii_lowercase().contains("pass") {
            continue;
        }
        let equals = skip_spaces(at);
        if chars.get(equals) == Some(&'=') {
            let quote = skip_spaces(equals + 1);
            if let Some(mark @ ('"' | '\'')) = chars.get(quote).copied() {
                out.extend(&chars[at..=quote]);
                out.push_str(REDACTED);
                // Up to the closing quote; to the end when there is none.
                at = quote + 1;
                while at < chars.len() && chars[at] != mark {
                    at += 1;
                }
            }
        } else if start > 0 && chars[start - 1] == '<' {
            while at < chars.len() && chars[at] != '>' {
                out.push(chars[at]);
                at += 1;
            }
            if at == chars.len() || chars[at - 1] == '/' {
                continue;
            }
            out.push('>');
            out.push_str(REDACTED);
            at += 1;
            // Up to the element's own end tag; to the end when there is none.
            while at < chars.len() && !(chars[at] == '<' && chars.get(at + 1) == Some(&'/')) {
                at += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_masked_wherever_the_tee_masks_it() {
        assert_eq!(
            redacted_text("<Parameters FN='4' KeyPass = 'qwerty 1' Path=\"c\"/>"),
            "<Parameters FN='4' KeyPass = '***' Path=\"c\"/>"
        );
        assert_eq!(
            redacted_text("<a><KEYPASS x='1'>qwerty</KEYPASS><b>2</b></a>"),
            "<a><KEYPASS x='1'>***</KEYPASS><b>2</b></a>"
        );
        assert_eq!(redacted_text("password='open"), "password='***");
        assert_eq!(redacted_text("<Pass/>текст"), "<Pass/>текст");
        let params = [json!("KeyPass"), json!("qwerty")];
        assert_eq!(
            redacted(0, &params),
            [Some("KeyPass".to_owned()), Some("***".to_owned())]
        );
        let params = [json!("KeyPath"), json!("c:\\keys\\a.dat")];
        assert_eq!(redacted(0, &params)[1].as_deref(), Some("***"));
        let params = [json!("fn"), json!("4000000001")];
        assert_eq!(redacted(0, &params)[1].as_deref(), Some("4000000001"));
    }

    #[test]
    fn a_binary_amount_is_read_to_its_kopeck_and_no_finer_one_is_guessed() {
        let amount = |value: Value| signed_amount(Some(&value));
        assert_eq!(amount(json!(100)).unwrap(), ("SumIn", "100".to_owned()));
        assert_eq!(
            amount(json!(-0.1 - 0.2)).unwrap(),
            ("SumOut", "0.30".to_owned())
        );
        assert_eq!(
            amount(json!("-12,50")).unwrap(),
            ("SumOut", "12,50".to_owned())
        );
        assert!(amount(json!(12.505))
            .unwrap_err()
            .text
            .contains("TOO_PRECISE"));
        for nothing in [json!(0), json!(0.0), json!(""), Value::Null, json!("-0")] {
            assert!(amount(nothing).unwrap_err().text.contains("NO_AMOUNT"));
        }
        assert!(amount(json!("сто"))
            .unwrap_err()
            .text
            .contains("BAD_NUMBER"));
    }
}
