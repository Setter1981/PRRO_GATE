//! Reading what a form sent: `multipart/form-data` (the cashier form, which may carry a key
//! file — the page has no scripts, so a file can only come this way) and the plain field
//! helpers the settings forms share.
//!
//! The multipart reader is deliberately small and strict: the boundary from the
//! `Content-Type`, parts each with a `Content-Disposition: form-data; name="…"` header, at
//! most [`MAX_PARTS`] of them, header blocks of at most [`MAX_HEADER_BYTES`]. Anything else
//! is refused. Every part's bytes are held in [`Zeroizing`] — a part may be a key password
//! or a key file — and wiped when dropped.

use std::collections::HashMap;

use axum::http::{header, HeaderMap};
use zeroize::Zeroizing;

/// Most parts a form may have.
pub const MAX_PARTS: usize = 16;
/// Largest header block of one part.
pub const MAX_HEADER_BYTES: usize = 1024;

/// One part of a `multipart/form-data` body.
pub struct Part {
    pub name: String,
    /// The file name the browser sent, for a file field (`None` for a text field).
    pub filename: Option<String>,
    pub data: Zeroizing<Vec<u8>>,
}

/// The parts of a form by field name (the first part of each name wins).
pub struct Multipart {
    parts: Vec<Part>,
}

impl Multipart {
    pub fn part(&self, name: &str) -> Option<&Part> {
        self.parts.iter().find(|p| p.name == name)
    }

    /// A text field as UTF-8 (`None` when absent or not UTF-8).
    pub fn text(&self, name: &str) -> Option<&str> {
        self.part(name)
            .and_then(|p| std::str::from_utf8(&p.data).ok())
    }
}

/// The boundary of a `multipart/form-data` request, from its `Content-Type`.
pub fn boundary(headers: &HeaderMap) -> Option<String> {
    let ct = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let mut parts = ct.split(';');
    if !parts
        .next()?
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return None;
    }
    parts.find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        if !k.trim().eq_ignore_ascii_case("boundary") {
            return None;
        }
        let v = v.trim().trim_matches('"');
        // RFC 2046: 1..70 characters.
        (!v.is_empty() && v.len() <= 70).then(|| v.to_string())
    })
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    // `windows(0)` would panic; a start past the end has no slice (`get` → `None`).
    if needle.is_empty() {
        return None;
    }
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// Split `key=value` / `key="value"` parameters of a header on `;` outside quotes.
fn params(value: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut pieces = Vec::new();
    for c in value.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            ';' if !quoted => pieces.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    pieces.push(cur);
    for p in pieces {
        if let Some((k, v)) = p.trim().split_once('=') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(v);
            out.push((k.trim().to_ascii_lowercase(), v.to_string()));
        }
    }
    out
}

/// Read a `multipart/form-data` body. `Err` — a body that is not one; the message is for
/// the person (Ukrainian).
pub fn parse(body: &[u8], boundary: &str) -> Result<Multipart, &'static str> {
    const BAD: &str =
        "Форму надіслано в незрозумілому вигляді. Оновіть сторінку й спробуйте ще раз.";
    let delim: Vec<u8> = [b"--", boundary.as_bytes()].concat();
    let mut close: Vec<u8> = b"\r\n".to_vec();
    close.extend_from_slice(&delim);
    if !body.starts_with(&delim) {
        return Err(BAD);
    }
    let mut pos = delim.len();
    let mut parts = Vec::new();
    loop {
        // After a delimiter: `--` ends the body, CRLF starts a part.
        if body[pos..].starts_with(b"--") {
            break;
        }
        if !body[pos..].starts_with(b"\r\n") {
            return Err(BAD);
        }
        pos += 2;
        if parts.len() == MAX_PARTS {
            return Err(BAD);
        }
        let headers_end = find(body, b"\r\n\r\n", pos).ok_or(BAD)?;
        if headers_end - pos > MAX_HEADER_BYTES {
            return Err(BAD);
        }
        let head = std::str::from_utf8(&body[pos..headers_end]).map_err(|_| BAD)?;
        let mut name = None;
        let mut filename = None;
        for line in head.split("\r\n") {
            let Some((k, v)) = line.split_once(':') else {
                return Err(BAD);
            };
            if !k.trim().eq_ignore_ascii_case("content-disposition") {
                continue;
            }
            let (kind, rest) = v.trim().split_once(';').unwrap_or((v.trim(), ""));
            if !kind.trim().eq_ignore_ascii_case("form-data") {
                return Err(BAD);
            }
            for (pk, pv) in params(rest) {
                match pk.as_str() {
                    "name" => name = Some(pv),
                    "filename" => filename = Some(pv),
                    _ => {}
                }
            }
        }
        let name = name.ok_or(BAD)?;
        let data_start = headers_end + 4;
        let data_end = find(body, &close, data_start).ok_or(BAD)?;
        parts.push(Part {
            name,
            filename,
            data: Zeroizing::new(body[data_start..data_end].to_vec()),
        });
        pos = data_end + close.len();
    }
    Ok(Multipart { parts })
}

/// A form field, trimmed; `None` when absent or blank.
pub fn opt(form: &HashMap<String, String>, name: &str) -> Option<String> {
    form.get(name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// A whole number typed into field `label`: `Err` names the field.
pub fn int(value: Option<&str>, label: &str) -> Result<Option<i64>, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => v
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("«{label}» — має бути ціле число.")),
    }
}

/// A number typed into field `label` (a decimal comma is taken as a point): `Err` names
/// the field. Only finite numbers.
pub fn number(value: Option<&str>, label: &str) -> Result<Option<f64>, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => v
            .replace(',', ".")
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(Some)
            .ok_or_else(|| format!("«{label}» — має бути число.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut b = Vec::new();
        for (name, file, data) in parts {
            b.extend_from_slice(b"--XyZ\r\n");
            match file {
                Some(f) => b.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\n\
                         Content-Type: application/octet-stream\r\n\r\n"
                    )
                    .as_bytes(),
                ),
                None => b.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                ),
            }
            b.extend_from_slice(data);
            b.extend_from_slice(b"\r\n");
        }
        b.extend_from_slice(b"--XyZ--\r\n");
        b
    }

    #[test]
    fn reads_text_and_file_parts_with_binary_data() {
        let key = [0u8, 13, 10, 45, 45, 255, 1];
        let b = body(&[
            ("csrf", None, b"tok"),
            ("key_file", Some("ключ; 1.jks"), &key),
            ("name", None, "Іван".as_bytes()),
        ]);
        let m = parse(&b, "XyZ").expect("parsed");
        assert_eq!(m.text("csrf"), Some("tok"));
        assert_eq!(m.text("name"), Some("Іван"));
        let f = m.part("key_file").unwrap();
        assert_eq!(f.filename.as_deref(), Some("ключ; 1.jks"));
        assert_eq!(&f.data[..], &key);
        assert!(m.part("missing").is_none());
    }

    #[test]
    fn refuses_what_is_not_a_form() {
        assert!(parse(b"plain text", "XyZ").is_err());
        assert!(parse(
            b"--XyZ\r\nContent-Disposition: form-data\r\n\r\nx\r\n--XyZ--",
            "XyZ"
        )
        .is_err());
        assert!(parse(
            b"--XyZ\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nno end",
            "XyZ"
        )
        .is_err());
        let many: Vec<(&str, Option<&str>, &[u8])> =
            (0..=MAX_PARTS).map(|_| ("a", None, &b"1"[..])).collect();
        assert!(parse(&body(&many), "XyZ").is_err());
        let exactly: Vec<(&str, Option<&str>, &[u8])> =
            (0..MAX_PARTS).map(|_| ("a", None, &b"1"[..])).collect();
        assert!(parse(&body(&exactly), "XyZ").is_ok());
    }

    /// The size limits are exact: at the limit accepted, one past it refused.
    #[test]
    fn part_headers_are_capped_at_max_header_bytes() {
        // A part whose header block is exactly `len` bytes (between the CRLF after the
        // delimiter and the blank line).
        let part = |len: usize| -> Vec<u8> {
            let fixed = "Content-Disposition: form-data; name=\"a\"\r\nX-Pad: ";
            let pad = "p".repeat(len - fixed.len());
            format!("--XyZ\r\n{fixed}{pad}\r\n\r\n1\r\n--XyZ--\r\n").into_bytes()
        };
        assert!(parse(&part(MAX_HEADER_BYTES), "XyZ").is_ok());
        assert!(parse(&part(MAX_HEADER_BYTES + 1), "XyZ").is_err());
        // Far below and far above as well (a division would let a huge header through).
        assert!(parse(&part(100), "XyZ").is_ok());
        assert!(parse(&part(MAX_HEADER_BYTES * 3), "XyZ").is_err());
    }

    #[test]
    fn a_boundary_is_one_to_seventy_characters() {
        let with = |b: &str| {
            let mut h = HeaderMap::new();
            h.insert(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={b}")
                    .parse()
                    .unwrap(),
            );
            boundary(&h)
        };
        let seventy = "b".repeat(70);
        assert_eq!(with(&seventy).as_deref(), Some(seventy.as_str()));
        assert_eq!(with(&"b".repeat(71)), None);
        assert_eq!(with("\"\""), None);
    }

    #[test]
    fn boundary_from_content_type() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=\"ab c\"".parse().unwrap(),
        );
        assert_eq!(boundary(&h).as_deref(), Some("ab c"));
        h.insert(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        assert_eq!(boundary(&h), None);
    }

    /// `find` from past the end of the haystack, from its very end, or for an empty needle
    /// finds nothing — and does not panic (a slice from past the end, or `windows(0)`,
    /// would).
    #[test]
    fn find_at_the_edges() {
        let hay = b"ab--cd";
        assert_eq!(find(hay, b"--", 0), Some(2));
        assert_eq!(find(hay, b"--", 2), Some(2));
        assert_eq!(find(hay, b"--", 3), None);
        assert_eq!(find(hay, b"cd", 4), Some(4));
        assert_eq!(find(hay, b"d", hay.len()), None);
        assert_eq!(find(hay, b"d", hay.len() + 1), None);
        assert_eq!(find(hay, b"", 0), None);
        assert_eq!(find(hay, b"", hay.len()), None);
        assert_eq!(find(b"", b"x", 0), None);
    }

    #[test]
    fn numbers() {
        assert_eq!(number(Some("20,5"), "x"), Ok(Some(20.5)));
        assert_eq!(number(Some(" "), "x"), Ok(None));
        assert!(number(Some("NaN"), "x").is_err());
        assert!(number(Some("inf"), "x").is_err());
        assert_eq!(int(Some("7"), "x"), Ok(Some(7)));
        assert!(int(Some("7.5"), "x").is_err());
    }
}
