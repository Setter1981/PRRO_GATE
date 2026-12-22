//! Reading the calls 1C makes through WebCheck's SECOND entrance, its server variant: the COM
//! class `WebCheckServer.ClassFiscal` (recorded as `Server.<method>`) and the equipment-driver
//! add-in `AddIn.vk_WebCheckServer` (recorded as `AddIn.Server.Call`).
//!
//! What is relied on here is the interface of that entrance:
//!
//! * The server class hands a fiscal call to the first entrance's method of the same name, its
//!   argument unchanged — so the argument of `Server.OpenShift` IS an `OpenShift` document. Its
//!   `FiscalReceipt` alone also takes 1C's own check package and converts it ([`check_document`]).
//! * The add-in's methods go by fixed numbers. `OpenShift`, `CloseShift`, `CashInOutcome` turn
//!   1C's parameters into the first entrance's document and leave it in parameter 1;
//!   `ProcessCheck` hands 1C's check package on and leaves it in parameter 2 AS IT WAS, not
//!   converted. The add-in calls the server class inside the process: no `Server.…` line follows.
//!
//! So every fiscal call of this entrance is restated as the first entrance's call with the
//! first entrance's document ([`read`]) and then translated by the one translation there is
//! ([`crate::translate`]). What cannot be restated without a guess is a [`Problem`].

use crate::decimal::{self, DecimalError};
use crate::spool::SpoolCall;
use crate::translate::{attr, clean_xml, elements, FISCAL_VERBS};

/// What the tee puts before the method's name of a call made through the server variant's COM
/// class: `Server.FiscalReceipt`.
pub const PREFIX: &str = "Server.";
/// The same for its add-in: `AddIn.Server.Call`, `AddIn.Server.SetProp`.
pub const ADD_IN_PREFIX: &str = "AddIn.Server.";
/// A method call of the add-in; `args` = the method's number, the name 1C looked it up under (or
/// null), the parameters; `out` = the parameters after the call.
pub const ADD_IN_CALL: &str = "AddIn.Server.Call";
const ADD_IN_SET_PROPERTY: &str = "AddIn.Server.SetProp";

/// The server class's methods that make no fiscal document and switch no mode. With the eight
/// of [`FISCAL_VERBS`] — it has them all — these are its 31 methods
/// (`windows/webcheck-tee/tools/classfiscalserver_methods.txt`).
const OTHER_METHODS: [&str; 23] = [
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

/// The add-in's fiscal methods: number, English and Russian name (1C may look a method up by
/// either), and the server class's method it calls.
const ADD_IN_FISCAL: [(u32, &str, &str, &str); 5] = [
    (5, "OpenShift", "ОткрытьСмену", "OpenShift"),
    (6, "CloseShift", "ЗакрытьСмену", "ReportZ"),
    (
        7,
        "CashInOutcome",
        "НапечататьЧекВнесенияВыемки",
        "CashInOut",
    ),
    (14, "ProcessCheck", "СформироватьЧек", "FiscalReceipt"),
    (
        18,
        "PrintXReport",
        "НапечататьОтчетБезГашения",
        "ReportX",
    ),
];

/// The add-in's method numbers are 0..=18.
const ADD_IN_LAST_METHOD: u32 = 18;

/// Why a fiscal call could not be restated as the first entrance's: a `not_mirrored` code of the
/// translator's and its detail.
pub type Problem = (&'static str, String);

/// A fiscal call of the second entrance, restated.
#[derive(Debug, Clone, PartialEq)]
pub struct Restated {
    /// The first entrance's call: its verb, and its document as the only argument — or, with a
    /// `problem`, what there was instead.
    pub call: SpoolCall,
    /// The register the call names outside the document (the add-in's parameter 0).
    pub register: Option<String>,
    pub problem: Option<Problem>,
    /// Through the add-in, not the COM class.
    pub add_in: bool,
}

impl Restated {
    /// The WebCheck register the call is about: as the call names it, else as its document does.
    pub fn register(&self) -> Option<String> {
        self.register
            .clone()
            .or_else(|| named_register(self.call.args.first()?.as_deref()?))
    }
}

/// The server variant keeps, per register, the reply of the register's LAST operation — the
/// printed document when it succeeded, a status text otherwise — and hands it out ONCE. This is
/// one such reply as 1C read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptReply {
    pub register: String,
    pub text: String,
}

/// The reply a recorded call read: `Server.StatusBarXML` (its argument names the register) or
/// the add-in's `GetDataKKT` (parameter 0; the reply in parameter 1). `None` for every other
/// call, and when there was none to read.
pub fn kept_reply(call: &SpoolCall) -> Option<KeptReply> {
    let (register, text) = if call.verb == "Server.StatusBarXML" {
        (
            named_register(call.args.first()?.as_deref()?)?,
            call.ret.as_deref()?,
        )
    } else if call.verb == ADD_IN_CALL && call.args.first()?.as_deref()?.trim() == "12" {
        (
            call.args.get(2)?.as_deref()?.trim().to_owned(),
            call.out.as_ref()?.get(1)?.as_deref()?,
        )
    } else {
        return None;
    };
    (!register.is_empty() && !text.trim().is_empty()).then(|| KeptReply {
        register,
        text: text.to_owned(),
    })
}

/// WebCheck's fiscal number of the receipt an add-in `ProcessCheck` made: its parameter 5.
pub fn add_in_receipt_number(call: &SpoolCall) -> Option<String> {
    if call.verb != ADD_IN_CALL || call.args.first()?.as_deref()?.trim() != "14" {
        return None;
    }
    let number = call.out.as_ref()?.get(5)?.as_deref()?.trim();
    (!number.is_empty()).then(|| number.to_owned())
}

/// What a recorded call is to the second entrance.
#[derive(Debug, Clone, PartialEq)]
pub enum Read {
    /// Not a call through it.
    NotServer,
    /// One of its calls that makes no fiscal document (settings, status, replies).
    Other,
    /// A method this program does not know: a `not_mirrored` code and what was called.
    Unknown(Problem),
    Fiscal(Box<Restated>),
}

/// Was the call made through WebCheck's server variant (its COM class or its add-in)?
pub fn is_server(call: &SpoolCall) -> bool {
    call.verb.starts_with(PREFIX) || call.verb.starts_with(ADD_IN_PREFIX)
}

/// Read a recorded call as one of the second entrance's.
pub fn read(call: &SpoolCall) -> Read {
    if call.verb.starts_with(ADD_IN_PREFIX) {
        read_add_in(call)
    } else if let Some(method) = call.verb.strip_prefix(PREFIX) {
        read_com(call, method)
    } else {
        Read::NotServer
    }
}

fn read_com(call: &SpoolCall, method: &str) -> Read {
    if OTHER_METHODS.contains(&method) {
        return Read::Other;
    }
    if !FISCAL_VERBS.contains(&method) {
        return Read::Unknown((
            "SERVER_METHOD_UNKNOWN",
            format!("{method} is not a method of the server variant this program knows"),
        ));
    }
    let mut restated = Restated {
        call: SpoolCall {
            verb: method.to_owned(),
            ..call.clone()
        },
        register: None,
        problem: None,
        add_in: false,
    };
    if method == "FiscalReceipt" {
        if let Some(argument) = call.args.first().and_then(|a| a.as_deref()) {
            match check_document(argument, None) {
                // Not a check package: the first entrance's document, as it is.
                Ok(None) => {}
                Ok(Some(document)) => restated.call.args = vec![Some(document)],
                Err(problem) => restated.problem = Some(problem),
            }
        }
    }
    Read::Fiscal(Box::new(restated))
}

fn read_add_in(call: &SpoolCall) -> Read {
    if call.verb == ADD_IN_SET_PROPERTY {
        return Read::Other;
    }
    let text = |list: &[Option<String>], index: usize| -> Option<String> {
        let text = list.get(index)?.as_deref()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let number = text(&call.args, 0);
    let name = text(&call.args, 1);
    // Only the number and the name: a parameter may be a secret (method 0 sets the key's).
    let unknown = || {
        Read::Unknown((
            "SERVER_ADDIN_METHOD_UNKNOWN",
            format!(
                "method number {}, recorded name {}",
                number.as_deref().unwrap_or("none"),
                name.as_deref().unwrap_or("none")
            ),
        ))
    };
    let method = number.as_deref().and_then(|n| n.parse::<u32>().ok());
    let method = match method {
        Some(method) if call.verb == ADD_IN_CALL && method <= ADD_IN_LAST_METHOD => method,
        _ => return unknown(),
    };
    // The number decides; a recorded name that is another method's says the numbers are not the
    // ones known here.
    let named = |(_, english, russian, _): &(u32, &str, &str, &str)| {
        name.as_deref().is_some_and(|name| {
            let name = name.to_lowercase();
            name == english.to_lowercase() || name == russian.to_lowercase()
        })
    };
    let Some(row) = ADD_IN_FISCAL.iter().find(|row| row.0 == method) else {
        return if ADD_IN_FISCAL.iter().any(named) {
            unknown()
        } else {
            Read::Other
        };
    };
    if name.is_some() && !named(row) {
        return unknown();
    }

    let before = |index: usize| text(&call.args, index + 2);
    let after = |index: usize| call.out.as_ref().and_then(|out| text(out, index));
    let register = before(0);
    let (document, problem) = match method {
        14 => match (before(2), register.as_deref()) {
            (None, _) => (None, None),
            (Some(package), None) => (
                Some(package),
                Some((
                    "MISSING_FN",
                    "ProcessCheck names no register in its parameter 0".to_owned(),
                )),
            ),
            (Some(package), Some(register)) => match check_document(&package, Some(register)) {
                Ok(Some(document)) => (Some(document), None),
                Ok(None) => (Some(package), None),
                Err(problem) => (Some(package), Some(problem)),
            },
        },
        18 => (
            register.as_deref().map(|register| {
                format!(
                    "<InputParameters><Parameters FN=\"{}\"/></InputParameters>",
                    escaped(register)
                )
            }),
            None,
        ),
        // The amount decides the direction; at 0 the add-in puts nothing into the document.
        7 if before(2).is_none_or(|amount| is_zero(&amount)) => (
            after(1),
            Some((
                "NO_AMOUNT",
                "the amount of CashInOutcome (its parameter 2) is 0".to_owned(),
            )),
        ),
        _ => (after(1), None),
    };
    Read::Fiscal(Box::new(Restated {
        call: SpoolCall {
            verb: row.3.to_owned(),
            args: document.map(Some).into_iter().collect(),
            ..call.clone()
        },
        register,
        problem,
        add_in: true,
    }))
}

/// Zero, or nothing at all.
fn is_zero(amount: &str) -> bool {
    matches!(
        decimal::kopecks(amount.trim().trim_start_matches('-')),
        Ok(0) | Err(DecimalError::Empty)
    )
}

/// The register an XML of WebCheck's or 1C's names by itself, if it does: `fn` on its root, its
/// parameters or a `check` element.
pub(crate) fn named_register(xml: &str) -> Option<String> {
    let cleaned = clean_xml(xml);
    let doc = roxmltree::Document::parse(&cleaned).ok()?;
    let root = doc.root_element();
    [
        Some(root),
        elements(root, "parameters").next(),
        elements(root, "check").next(),
    ]
    .into_iter()
    .flatten()
    .find_map(|node| attr(node, "fn"))
    .map(str::trim)
    .filter(|v| !v.is_empty())
    .map(str::to_owned)
}

// ── 1C's check package ──────────────────────────────────────────────────────

/// 1C's check package (`<CheckPackage>`, the equipment driver's receipt) as the first
/// entrance's `<Check>` for `register` — the one it names itself when `None`.
///
/// `Ok(None)`: `xml` is no check package (nor, perhaps, XML at all): it is handed on as it is.
/// The attributes of the result carry the package's own text wherever there is one: a number
/// that is none is then refused by the translation, as in any receipt.
pub fn check_document(xml: &str, register: Option<&str>) -> Result<Option<String>, Problem> {
    let cleaned = clean_xml(xml);
    let Ok(doc) = roxmltree::Document::parse(&cleaned) else {
        return Ok(None);
    };
    let root = doc.root_element();
    if !root.tag_name().name().eq_ignore_ascii_case("checkpackage") {
        return Ok(None);
    }
    let parameters = elements(root, "parameters").next();
    let parameter = |name: &str| parameters.and_then(|p| filled(p, name));
    let Some(payment_type) = parameter("paymenttype").and_then(|v| v.parse::<i64>().ok()) else {
        // The server class hands such a package on unconverted, and the first entrance
        // refuses it.
        return Err((
            "UNEXPECTED_ROOT",
            "a check package without a paymenttype that is a number".to_owned(),
        ));
    };
    let Some(register) = register.map(str::to_owned).or_else(|| named_register(xml)) else {
        return Err((
            "MISSING_FN",
            "the check package names no fiscal number".to_owned(),
        ));
    };

    let mut check = Element::new("Check");
    check.put("FN", &register);
    check.put(
        "OperationType",
        &payment_type.saturating_sub(1).max(0).to_string(),
    );
    if let Some(uuid) = parameter("uuid") {
        check.put("uuid", uuid);
    }
    let mut goods = String::new();
    for line in elements(root, "fiscalstring") {
        goods.push_str(&good(line)?);
    }
    let payments = match elements(root, "payments").next() {
        Some(payments) => payment_rows(payments)?,
        None => String::new(),
    };
    // Free text lines: 1C's own, as they are.
    let text = elements(root, "l")
        .next()
        .and_then(|l| cleaned.get(l.range()))
        .unwrap_or("");
    Ok(Some(check.around(&format!(
        "<Goods>{goods}</Goods><Payments>{payments}</Payments>{text}"
    ))))
}

/// One `<FiscalString>` → one `<Good>`. The discount lives in price × quantity − sum, as in every
/// receipt of WebCheck's (`PriceWithDiscount` is not used).
fn good(line: roxmltree::Node<'_, '_>) -> Result<String, Problem> {
    let mut good = Element::new("Good");
    let quantity = filled(line, "quantity").unwrap_or("1");
    let sum = filled(line, "sumwithdiscount").unwrap_or("");
    good.put("Code", "000");
    good.put("Name", filled(line, "name").unwrap_or(""));
    good.put("Quantity", quantity);
    good.put("Sum", sum);
    match filled(line, "price").filter(|price| !is_zero(price) && !price.starts_with('-')) {
        Some(price) => good.put("Price", price),
        None => good.put(
            "Price",
            &price_of(sum, filled(line, "discountsum").unwrap_or("0"), quantity)?,
        ),
    }
    good.put(
        "TaxRate",
        &tax_letter(filled(line, "tax").unwrap_or(""))?,
    );
    for (from, to) in [
        ("uktzed", "Uktzed"),
        ("excisestamp", "Excisestamp"),
        ("barcode", "Barcode"),
        ("avans", "Avans"),
        ("avansm", "AvansM"),
    ] {
        if let Some(value) = filled(line, from) {
            good.put(to, value);
        }
    }
    Ok(good.empty())
}

/// The price of a line that names none: (sum + discount) / quantity. Only when that is a whole
/// number of kopecks — how WebCheck would round another is not guessed.
fn price_of(sum: &str, discount: &str, quantity: &str) -> Result<String, Problem> {
    let number = |what: &str, text: &str, scale: u32| -> Result<i128, Problem> {
        let (negative, digits) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let value = decimal::parse_scaled(digits, scale).map_err(|e| {
            let code = match e {
                DecimalError::TooPrecise => "TOO_PRECISE",
                _ => "BAD_NUMBER",
            };
            (code, format!("{what} of a line without a price: {e:?}"))
        })?;
        Ok(if negative {
            -i128::from(value)
        } else {
            i128::from(value)
        })
    };
    let full = number("the sum", sum, 2)? + number("the discount", discount, 2)?;
    let quantity = number("the quantity", quantity, 3)?;
    if quantity <= 0 || full < 0 {
        return Err((
            "BAD_NUMBER",
            "a line without a price has no quantity or a negative sum".to_owned(),
        ));
    }
    if full * 1000 % quantity != 0 {
        return Err((
            "TOO_PRECISE",
            "a line names no price, and its sum / quantity is not whole kopecks".to_owned(),
        ));
    }
    let kopecks = full * 1000 / quantity;
    Ok(format!("{}.{:02}", kopecks / 100, kopecks % 100))
}

/// A check package's `tax` as WebCheck's tax letter. A rate alone (`20`) is a letter only by the
/// WebCheck register's own tax table, which the mirror does not have: not guessed.
fn tax_letter(tax: &str) -> Result<String, Problem> {
    let letter = match tax.to_lowercase().as_str() {
        "none" => "Ж",
        "20/5" => "ГА",
        "0/5" => "ГБ",
        "20/75" => "ДА",
        "0/75" => "ДБ",
        rate if rate.bytes().any(|b| b.is_ascii_digit())
            && rate
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b',' | b'-' | b'+')) =>
        {
            return Err((
                "SERVER_TAX_RATE_UNMAPPED",
                format!("a line's tax is the rate {rate}; its letter is in the register's own tax table"),
            ))
        }
        _ => return Ok(tax.to_uppercase()),
    };
    Ok(letter.to_owned())
}

/// `<Payments>` → `<Payment>` rows: the numbered amounts (`pay0` = form 1, …) when any of them is
/// more than zero, and only those; otherwise the four named ones.
fn payment_rows(payments: roxmltree::Node<'_, '_>) -> Result<String, Problem> {
    let mut numbered: Vec<(u32, &str)> = payments
        .attributes()
        .filter_map(|a| {
            let name = a.name().to_ascii_lowercase();
            let index = name.strip_prefix("pay")?.parse::<u32>().ok()?;
            let amount = a.value().trim();
            (!is_zero(amount) && !amount.starts_with('-'))
                .then_some((index.checked_add(1)?, amount))
        })
        .collect();
    numbered.sort_by_key(|(id, _)| *id);
    let row = |id: u32, amount: &str, tendered: Option<&str>| {
        let mut payment = Element::new("Payment");
        payment.put("ID", &id.to_string());
        payment.put("Sum", amount);
        if let Some(tendered) = tendered {
            payment.put("SMB", tendered);
        }
        payment.empty()
    };
    if !numbered.is_empty() {
        return Ok(numbered
            .iter()
            .map(|(id, amount)| {
                let tendered = filled(payments, "smb").filter(|_| *id == 1);
                row(*id, amount, tendered)
            })
            .collect());
    }
    if filled(payments, "advancepayment").is_some_and(|amount| !is_zero(amount)) {
        return Err((
            "SERVER_ADVANCE_PAYMENT_UNMAPPED",
            "an advance payment goes to the register's own form «Сертифікат», whose number is not in the recording".to_owned(),
        ));
    }
    Ok([(1, "cash"), (2, "electronicpayment"), (3, "credit")]
        .iter()
        .filter_map(|(id, name)| Some((*id, filled(payments, name)?)))
        .filter(|(_, amount)| !is_zero(amount))
        .map(|(id, amount)| row(id, amount, None))
        .collect())
}

/// An attribute's text, trimmed; `None` when absent or empty.
fn filled<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
    attr(node, name).map(str::trim).filter(|v| !v.is_empty())
}

/// An element being written: its start tag with the attributes so far.
struct Element {
    name: &'static str,
    start: String,
}

impl Element {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            start: format!("<{name}"),
        }
    }
    fn put(&mut self, name: &str, value: &str) {
        self.start
            .push_str(&format!(" {name}=\"{}\"", escaped(value)));
    }
    fn empty(self) -> String {
        format!("{}/>", self.start)
    }
    fn around(self, inside: &str) -> String {
        format!("{}>{inside}</{}>", self.start, self.name)
    }
}

/// `text` as an attribute's value.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push_str(&format!("&#{};", u32::from(c))),
            _ => out.push(c),
        }
    }
    out
}
