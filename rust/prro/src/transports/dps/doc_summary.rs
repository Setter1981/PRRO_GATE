//! What can be read out of a document the tax service returns (`lastChk`'s signed content):
//! the register (`<DAT FN>`), the taxpayer's digits (`<DAT TN>`), the local number (`<DAT DI>`),
//! the document kind (`<C T>` / `<Z NO>`), the offline code (`<MAC ID>`) and `<TS>`.
//!
//! Moved here from the live protocol harness (`tests/live_dps_protocol_experiments.rs`), which
//! now calls this function. Small and byte-tolerant on purpose: the content may be another
//! program's XML in windows-1251; only ASCII attributes are read, so `String::from_utf8_lossy`
//! over the bytes is enough, and nothing here can panic — an absent or unreadable field is
//! `None`, garbage is an empty summary.
//!
//! The summary is advisory evidence only (which register, which kind of document, the Z
//! number). A chain seed is never taken from it: a seed comes from the hash of the raw signed
//! content (`services::reconciliation::adopt`).

/// The fields read out of one document. `Default` = nothing readable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocSummary {
    /// `<DAT FN>`.
    pub fiscal_number: Option<String>,
    /// The digits of `<DAT TN>` (a `ПН ` prefix and any other non-digit dropped); `None` when
    /// it carries no digit.
    pub tn_digits: Option<String>,
    /// `<DAT DI>`.
    pub di: Option<u32>,
    /// `<DAT ZN>`.
    pub zn: Option<String>,
    /// `<C T>` — 0 sale, 1 return, 2 service, 108 shift open, 109 offline BEGIN, 110 offline
    /// END, 112 a request for offline codes, ….
    pub c_type: Option<String>,
    /// `<Z NO>` — present on a Z report.
    pub z_no: Option<u32>,
    /// `<MAC ID>` — present on a document issued offline.
    pub mac_id: Option<String>,
    /// `<TS>`.
    pub ts: Option<String>,
}

impl DocSummary {
    /// The document kind in words: `Z(NO=…)`, `SHIFT_OPEN`, `OFFLINE_BEGIN`, `OFFLINE_END`,
    /// `SALE`, `RETURN`, `C(T=…)` for any other `<C T>` (a code request is `C(T=112)`), or
    /// `UNKNOWN`.
    pub fn kind(&self) -> String {
        if let Some(no) = self.z_no {
            return format!("Z(NO={no})");
        }
        match self.c_type.as_deref() {
            Some("108") => "SHIFT_OPEN".into(),
            Some("109") => "OFFLINE_BEGIN".into(),
            Some("110") => "OFFLINE_END".into(),
            Some("0") => "SALE".into(),
            Some("1") => "RETURN".into(),
            Some(t) => format!("C(T={t})"),
            None => "UNKNOWN".into(),
        }
    }
}

/// Attributes of the first `<name ...>` element as (name, value) pairs; both quote styles,
/// blanks around `=` allowed (WebCheck writes `<RQ V ='1'>`, `<DAT  FN='..'>`). A longer name
/// that starts the same (`<CA` for `<C`) is not this element.
fn element_attrs(text: &str, name: &str) -> Option<Vec<(String, String)>> {
    let open = format!("<{name}");
    let mut from = 0;
    while let Some(pos) = text[from..].find(&open) {
        let start = from + pos + open.len();
        let next = text[start..].chars().next()?;
        if next == '>' || next == '/' || next.is_whitespace() {
            let end = start + text[start..].find('>')?;
            return Some(parse_attrs(&text[start..end]));
        }
        from = start;
    }
    None
}

fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i <= chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == '/') {
            i += 1;
        }
        let name_start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '=' {
            i += 1;
        }
        let name: String = chars[name_start..i].iter().collect();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            break;
        }
        i += 1;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || (chars[i] != '\'' && chars[i] != '"') {
            break;
        }
        let quote = chars[i];
        i += 1;
        let value_start = i;
        while i < chars.len() && chars[i] != quote {
            i += 1;
        }
        let value: String = chars[value_start..i.min(chars.len())].iter().collect();
        i += 1;
        if !name.is_empty() {
            out.push((name, value));
        }
    }
    out
}

fn attr(attrs: &[(String, String)], name: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

/// Read the summary out of a document's XML (the signed content, cp1251 or UTF-8 bytes).
/// Never panics; garbage gives `DocSummary::default()`.
pub fn parse_doc_summary(xml: &[u8]) -> DocSummary {
    let text = String::from_utf8_lossy(xml);
    let mut s = DocSummary::default();
    if let Some(a) = element_attrs(&text, "DAT") {
        s.fiscal_number = attr(&a, "FN");
        s.tn_digits = attr(&a, "TN")
            .map(|v| v.chars().filter(char::is_ascii_digit).collect::<String>())
            .filter(|d| !d.is_empty());
        s.di = attr(&a, "DI").and_then(|v| v.trim().parse().ok());
        s.zn = attr(&a, "ZN");
    }
    s.c_type = element_attrs(&text, "C").and_then(|a| attr(&a, "T"));
    s.z_no = element_attrs(&text, "Z")
        .and_then(|a| attr(&a, "NO"))
        .and_then(|v| v.trim().parse().ok());
    s.mac_id = element_attrs(&text, "MAC").and_then(|a| attr(&a, "ID"));
    s.ts = text.find("<TS>").and_then(|i| {
        let rest = &text[i + 4..];
        rest.find("</TS>").map(|j| rest[..j].to_string())
    });
    s
}
