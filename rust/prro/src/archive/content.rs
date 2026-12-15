//! What the archive reads out of one document in the state's document format — the facts a
//! record's claims are checked against, and the only facts the archive indexes.
//!
//! The register (`<DAT FN>`), the local number (`<DAT DI>`), the kind (`<Z>` / `<C T>`), the Z
//! number (`<Z NO>`), the signed time (`<TS>`, Kyiv local), the offline code (`<MAC ID>`), the
//! back-link (the content of `<MAC>`) and, where the document has one, its total. The common
//! fields come from the same tolerant reader adoption uses
//! (`transports::dps::doc_summary`): only ASCII attributes are read, so any document's bytes
//! (windows-1251 or UTF-8) do; nothing here can panic. A document without a register, a
//! time, a kind or with a back-link that is not a hash is not one of the state's format: the
//! record is refused.

use chrono::NaiveDateTime;
use prro_archive_contract::{parse_hex32, Kind};

use crate::transports::dps::doc_summary::parse_doc_summary;

/// The facts of one document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocFacts {
    pub register_fn: String,
    pub kind: Kind,
    /// `<C T>` as written (`None` on a Z report).
    pub c_type: Option<String>,
    pub z_number: Option<u32>,
    pub local_number: Option<u32>,
    pub issued_at: NaiveDateTime,
    /// `<MAC ID>` — present on a document issued offline.
    pub offline_code: Option<String>,
    /// The content of `<MAC>`; `None` when it is empty.
    pub previous_hash: Option<[u8; 32]>,
    /// `<E SM>` of a sale, a return or a cash advance; `<I SM>` / `<O SM>` of a service
    /// document. `None` for any other kind, or when it is not a number.
    pub total_kop: Option<i64>,
}

/// Where the attribute text of the first `<name …>` element lies (between the name and the
/// `>`, which follows the range); a longer name that starts the same (`<CA` for `<C`, `<EPZ`
/// for `<E`) is not this element.
fn element_span(text: &str, name: &str) -> Option<std::ops::Range<usize>> {
    let open = format!("<{name}");
    let mut from = 0;
    while let Some(pos) = text[from..].find(&open) {
        let start = from + pos + open.len();
        let next = text[start..].chars().next()?;
        if next == '>' || next == '/' || next.is_whitespace() {
            let end = start + text[start..].find('>')?;
            return Some(start..end);
        }
        from = start;
    }
    None
}

/// The attribute text of the first `<name …>` element.
fn element<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    element_span(text, name).map(|span| &text[span])
}

/// The value of attribute `name` in an element's attribute text; either quote, blanks
/// around `=` allowed.
fn attribute(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let found = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return None;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'\'' && bytes[i] != b'"') {
            return None;
        }
        let quote = bytes[i];
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let value = &attrs[value_start..i.min(bytes.len())];
        i += 1;
        if found == name {
            return Some(value.to_string());
        }
    }
    None
}

/// The content of `<MAC …>…</MAC>`: `Ok(None)` when empty or absent, `Err` when it is not a
/// hash.
fn back_link(text: &str) -> Result<Option<[u8; 32]>, &'static str> {
    let Some(span) = element_span(text, "MAC") else {
        return Ok(None);
    };
    // The content starts after the `>` that follows the attributes.
    let open_end = span.end + 1;
    let Some(len) = text.get(open_end..).and_then(|rest| rest.find("</MAC>")) else {
        return Err("the <MAC> element is not closed");
    };
    let content = text[open_end..open_end + len].trim();
    if content.is_empty() {
        return Ok(None);
    }
    parse_hex32(content)
        .map(Some)
        .ok_or("the <MAC> content is not a SHA-256 hash")
}

/// The number in attribute `attr` of the first `<name>` element.
fn number(text: &str, name: &str, attr: &str) -> Option<i64> {
    attribute(element(text, name)?, attr)?.trim().parse().ok()
}

/// Read a document. `Err` names what is missing — never content.
pub fn read_document(xml: &[u8]) -> Result<DocFacts, &'static str> {
    let text = String::from_utf8_lossy(xml);
    let summary = parse_doc_summary(xml);
    let register_fn = summary
        .fiscal_number
        .clone()
        .filter(|f| !f.trim().is_empty())
        .ok_or("no register (<DAT FN>)")?;
    let has_z = element(&text, "Z").is_some();
    let kind = Kind::from_state_codes(summary.c_type.as_deref(), has_z)
        .ok_or("neither <C T> nor <Z>: not a document of the state's format")?;
    let ts = summary.ts.as_deref().map(str::trim).ok_or("no <TS>")?;
    let issued_at = NaiveDateTime::parse_from_str(ts, "%Y%m%d%H%M%S")
        .map_err(|_| "<TS> is not YYYYMMDDHHMMSS")?;
    if has_z && summary.z_no.is_none() {
        return Err("a <Z> without a number");
    }
    let previous_hash = back_link(&text)?;
    let total_kop = match kind {
        Kind::Sale | Kind::Return | Kind::CashAdvance => number(&text, "E", "SM"),
        Kind::Service => number(&text, "I", "SM").or_else(|| number(&text, "O", "SM")),
        _ => None,
    };
    Ok(DocFacts {
        register_fn: register_fn.trim().to_string(),
        kind,
        c_type: if has_z { None } else { summary.c_type.clone() },
        z_number: if has_z { summary.z_no } else { None },
        local_number: summary.di,
        issued_at,
        offline_code: summary.mac_id.clone().filter(|id| !id.is_empty()),
        previous_hash,
        total_kop,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_sale() {
        let xml = br#"<RQ V="1"><DAT DI="7" FN="8000000001" TN="1" V="1" ZN="0"><C T="0"><P N="1" SM="100"></P><M N="2" SM="100"></M><E N="3" SM="100"></E></C><TS>20261102100000</TS></DAT><MAC>"#;
        let mut doc = xml.to_vec();
        doc.extend("ab".repeat(32).as_bytes());
        doc.extend_from_slice(b"</MAC></RQ>");
        let facts = read_document(&doc).unwrap();
        assert_eq!(facts.register_fn, "8000000001");
        assert_eq!(facts.kind, Kind::Sale);
        assert_eq!(facts.local_number, Some(7));
        assert_eq!(facts.total_kop, Some(100));
        assert_eq!(facts.previous_hash, Some([0xab; 32]));
        assert_eq!(facts.offline_code, None);
        assert_eq!(
            facts.issued_at,
            NaiveDateTime::parse_from_str("20261102100000", "%Y%m%d%H%M%S").unwrap()
        );
    }

    #[test]
    fn reads_an_offline_z_and_a_code_request() {
        let z = br#"<RQ><DAT DI="9" FN="8000000001" TN="1" V="1" ZN="4"><Z NO="4"><NC NI="1" NO="0"></NC></Z><TS>20261102200000</TS></DAT><MAC ID='77.1.2'></MAC></RQ>"#;
        let facts = read_document(z).unwrap();
        assert_eq!(facts.kind, Kind::ZReport);
        assert_eq!(facts.z_number, Some(4));
        assert_eq!(facts.offline_code.as_deref(), Some("77.1.2"));
        assert_eq!(facts.previous_hash, None);
        let request = b"<RQ V = '1'><DAT FN='8000000001' TN='1' ZN='' DI='1' V='1'><C T='112'><H SIZE='1'></H></C><TS>20261102200000</TS></DAT><MAC></MAC></RQ>";
        assert_eq!(read_document(request).unwrap().kind, Kind::CodeRequest);
    }

    #[test]
    fn refuses_what_is_not_a_document() {
        assert!(read_document(b"garbage").is_err());
        assert!(read_document(b"<DAT FN='1'><C T='0'></C><TS>bad</TS></DAT>").is_err());
        assert!(
            read_document(b"<DAT FN='1'><C T='0'></C><TS>20261102100000</TS></DAT><MAC>xyz</MAC>")
                .is_err()
        );
    }
}
