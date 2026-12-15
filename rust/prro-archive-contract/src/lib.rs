//! The archive exchange format, version 1 — `prro-archive/1`.
//!
//! A source-neutral file that carries the signed documents of ONE register into the gateway's
//! archive (`prro admin archive-import`). Whatever program issued the documents, a migration
//! tool writes this file; the gateway knows only this format and the state's document format
//! carried inside it. The source program is an opaque string in the header: stored and shown,
//! never interpreted.
//!
//! This crate is what both sides share: the serde types, the structural rules
//! ([`Record::check`]), a [`Writer`] that cannot produce a file the [`Reader`] would refuse,
//! and the [`Reader`]. A tool depends on it by path; it never depends on the gateway (`prro`).
//!
//! # The file
//!
//! gzip (RFC 1952; one or more members) of JSON Lines — UTF-8, one JSON object per line, each
//! line ended by `\n` (no `\r`), at most [`MAX_LINE_BYTES`] bytes:
//!
//! ```text
//! line 1        {"header":  Header}
//! lines 2..n-1  {"record":  Record}    one per document, oldest first (chain order)
//! line n        {"trailer": Trailer}   then the end of the file (one final "\n" allowed)
//! ```
//!
//! Every object refuses fields it does not know. An optional field is left out or `null`.
//! Bytes are standard base64 with padding (RFC 4648 §4); hashes are SHA-256 in hex (64 digits,
//! either case).
//!
//! ## Header
//! * `schema_version` — exactly [`SCHEMA_VERSION`]; any other value is refused before the rest
//!   of the header is read;
//! * `producer` — `{name, version}` of the tool that wrote the file (1..=128 characters each);
//! * `source_program` — the program that issued the documents, as the tool names it
//!   (1..=128 characters; opaque);
//! * `register_fn` — the register's fiscal number (1..=20 ASCII digits); every record is of
//!   this register;
//! * `period` — `{from, to}`, `YYYY-MM-DD` (Kyiv local dates, `from <= to`); every record's
//!   `issued_at` falls on one of these days;
//! * `anchor_content_sha256` — the `content_sha256` of the newest document the file carries
//!   that is not `VOIDED` (the file's chain tip); `null` only when there is none;
//! * `counts` — records per [`Kind`] (by its name); kinds with none may be left out;
//! * `created_at` — optional, informational (at most 64 characters).
//!
//! ## Record — one document
//! * `register_fn` — the header's;
//! * `kind` — a [`Kind`], as the state's document format names it ([`Kind::from_state_codes`]);
//! * `status` — `ISSUED`, `VOIDED` (signed but never issued: kept, never shown as issued) or
//!   `UNDELIVERED` (issued offline and not yet delivered to the tax service — the gateway
//!   refuses the WHOLE file while one is in it: such a register is not ready to be archived);
//! * `issued_at` — `YYYY-MM-DDTHH:MM:SS`, the document's own signed time (`<TS>`, Kyiv local);
//! * `fiscal_id` — the tax service's number of the document; for a document issued offline,
//!   its offline number (= `offline_code`). Required for `ISSUED` (except a `CODE_REQUEST`);
//!   1..=64 printable ASCII characters, no blanks;
//! * `issued_offline` — the document carries an offline code (`<MAC ID>`); then
//!   `offline_code` is that code, else `offline_code` is absent;
//! * `local_number` (`<DAT DI>`), `z_number` (`<Z NO>`; required on, and only on, a
//!   `Z_REPORT`), `total_kop` — claims the gateway re-reads from the content;
//! * `content` — `{signed_b64, xml_b64}`, at least one: the signed original (an ATTACHED CMS
//!   whose content is the document) and / or the document's XML bytes exactly as signed. When
//!   both are given the signed content must equal the XML byte for byte. Give the signed
//!   original alone when there is one (the XML is inside it); the XML alone only when there
//!   is no signed form;
//! * `content_sha256` — SHA-256 of the document's XML bytes (the signed content);
//! * `previous_hash` — what the document names as the previous document's hash (the content
//!   of its `<MAC>`); `null` when it names none;
//! * `server_answer` — `{kind, data_b64}`: `SIGNED_ANSWER` with the tax service's signed answer
//!   bytes, `FISCAL_NUMBER_ONLY` (only the number in `fiscal_id` is known) or `NONE` (no
//!   `data_b64` for either of the last two); absent = `NONE`;
//! * `shift_ref`, `offline_session_ref`, `source_record_id` — opaque source ids (at most 256
//!   characters each): stored and shown, never interpreted;
//! * `extras` — any JSON value from the source (for example readable receipt lines): stored,
//!   never interpreted.
//!
//! ## Trailer
//! * `record_count` — the number of record lines;
//! * `lines_sha256` — SHA-256 over the exact bytes of every line before the trailer (header
//!   and records), each with its terminating `\n`.
//!
//! The reader also checks that `counts` and `anchor_content_sha256` agree with the records.
//! What it cannot check — that the claims agree with the documents themselves, the chain of
//! `previous_hash` back-links, the signed content against the XML — the gateway checks on
//! import.

use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The schema version this crate reads and writes.
pub const SCHEMA_VERSION: &str = "prro-archive/1";

/// The longest line, its `\n` included.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

const MAX_NAME_CHARS: usize = 128;
const MAX_REF_CHARS: usize = 256;
const MAX_ID_CHARS: usize = 64;
const MAX_REGISTER_DIGITS: usize = 20;

// ─── Types ───────────────────────────────────────────────────────────────────────────────

/// One line of the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Line {
    Header(Box<Header>),
    Record(Box<Record>),
    Trailer(Trailer),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub schema_version: String,
    pub producer: Producer,
    pub source_program: String,
    pub register_fn: String,
    pub period: Period,
    #[serde(default)]
    pub anchor_content_sha256: Option<String>,
    #[serde(default)]
    pub counts: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Producer {
    pub name: String,
    pub version: String,
}

/// Kyiv local dates, `YYYY-MM-DD`, both days included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Period {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub register_fn: String,
    pub kind: Kind,
    pub status: Status,
    pub issued_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiscal_id: Option<String>,
    pub issued_offline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_kop: Option<i64>,
    pub content: Content,
    pub content_sha256: String,
    #[serde(default)]
    pub previous_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_answer: Option<ServerAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_session_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_record_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extras: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Content {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xml_b64: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerAnswer {
    pub kind: AnswerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_b64: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnswerKind {
    #[serde(rename = "SIGNED_ANSWER")]
    SignedAnswer,
    #[serde(rename = "FISCAL_NUMBER_ONLY")]
    FiscalNumberOnly,
    #[serde(rename = "NONE")]
    NoAnswer,
}

impl AnswerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AnswerKind::SignedAnswer => "SIGNED_ANSWER",
            AnswerKind::FiscalNumberOnly => "FISCAL_NUMBER_ONLY",
            AnswerKind::NoAnswer => "NONE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    Issued,
    Voided,
    Undelivered,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Issued => "ISSUED",
            Status::Voided => "VOIDED",
            Status::Undelivered => "UNDELIVERED",
        }
    }
}

/// What a document is, as the state's document format says it: `<Z>` is a Z report, else the
/// `T` of `<C>` ([`Kind::from_state_codes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Kind {
    /// `<C T="0">`.
    Sale,
    /// `<C T="1">`.
    Return,
    /// `<C T="2">` — service cash in / out.
    Service,
    /// `<C T="8">` — cash handed out against a payment card.
    CashAdvance,
    /// `<C T="108">`.
    ShiftOpen,
    /// `<Z>`.
    ZReport,
    /// `<C T="109">`.
    OfflineBegin,
    /// `<C T="110">`.
    OfflineEnd,
    /// `<C T="112">` — a request for offline codes.
    CodeRequest,
    /// Any other `<C T>`.
    Other,
}

impl Kind {
    pub const ALL: [Kind; 10] = [
        Kind::Sale,
        Kind::Return,
        Kind::Service,
        Kind::CashAdvance,
        Kind::ShiftOpen,
        Kind::ZReport,
        Kind::OfflineBegin,
        Kind::OfflineEnd,
        Kind::CodeRequest,
        Kind::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Sale => "SALE",
            Kind::Return => "RETURN",
            Kind::Service => "SERVICE",
            Kind::CashAdvance => "CASH_ADVANCE",
            Kind::ShiftOpen => "SHIFT_OPEN",
            Kind::ZReport => "Z_REPORT",
            Kind::OfflineBegin => "OFFLINE_BEGIN",
            Kind::OfflineEnd => "OFFLINE_END",
            Kind::CodeRequest => "CODE_REQUEST",
            Kind::Other => "OTHER",
        }
    }

    pub fn from_name(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == name)
    }

    /// The kind of a document in the state's format: `has_z_element` — it has a `<Z>`
    /// element; `c_type` — the `T` attribute of its `<C>` element. `None` when it has
    /// neither: not a document of the state's format.
    pub fn from_state_codes(c_type: Option<&str>, has_z_element: bool) -> Option<Kind> {
        if has_z_element {
            return Some(Kind::ZReport);
        }
        Some(match c_type?.trim() {
            "0" => Kind::Sale,
            "1" => Kind::Return,
            "2" => Kind::Service,
            "8" => Kind::CashAdvance,
            "108" => Kind::ShiftOpen,
            "109" => Kind::OfflineBegin,
            "110" => Kind::OfflineEnd,
            "112" => Kind::CodeRequest,
            _ => Kind::Other,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trailer {
    pub record_count: u64,
    pub lines_sha256: String,
}

// ─── Refusals ────────────────────────────────────────────────────────────────────────────

/// Why a file (or a record about to be written) is refused. Each has a stable name
/// ([`Code::as_str`]) — scripts and the gateway's audit rows use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Code {
    /// The file ends before its trailer.
    Truncated,
    /// The bytes could not be read.
    ReadFailed,
    /// A line is longer than [`MAX_LINE_BYTES`].
    LineTooLong,
    /// The first line is not a header.
    HeaderMissing,
    /// The header names a schema version this reader does not know.
    UnknownSchemaVersion,
    /// The header breaks a rule of the format.
    HeaderInvalid,
    /// A line is not one JSON object of this format (bad JSON, an unknown field, a wrong type,
    /// a second header, a carriage return).
    LineUnparseable,
    /// A record breaks a rule of the format (the detail names the field).
    RecordInvalid,
    /// A record is of another register than the header's.
    WrongRegister,
    /// A record's `issued_at` is outside the header's period.
    OutsidePeriod,
    /// The trailer's count or hash does not match the lines before it.
    TrailerMismatch,
    /// Something follows the trailer.
    DataAfterTrailer,
    /// The header's `counts` do not match the records.
    CountsMismatch,
    /// The header's `anchor_content_sha256` is not the newest non-voided record's.
    AnchorClaimMismatch,
    /// The [`Writer`] could not write its output.
    WriteFailed,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::Truncated => "TRUNCATED",
            Code::ReadFailed => "READ_FAILED",
            Code::LineTooLong => "LINE_TOO_LONG",
            Code::HeaderMissing => "HEADER_MISSING",
            Code::UnknownSchemaVersion => "UNKNOWN_SCHEMA_VERSION",
            Code::HeaderInvalid => "HEADER_INVALID",
            Code::LineUnparseable => "LINE_UNPARSEABLE",
            Code::RecordInvalid => "RECORD_INVALID",
            Code::WrongRegister => "WRONG_REGISTER",
            Code::OutsidePeriod => "OUTSIDE_PERIOD",
            Code::TrailerMismatch => "TRAILER_MISMATCH",
            Code::DataAfterTrailer => "DATA_AFTER_TRAILER",
            Code::CountsMismatch => "COUNTS_MISMATCH",
            Code::AnchorClaimMismatch => "ANCHOR_CLAIM_MISMATCH",
            Code::WriteFailed => "WRITE_FAILED",
        }
    }
}

/// A refusal: its code, the 1-based line it is about (when it is about one) and what was
/// wrong — in words that never quote document content.
#[derive(Debug)]
pub struct FormatError {
    pub code: Code,
    pub line: Option<u64>,
    pub detail: String,
    /// For [`Code::Truncated`] / [`Code::ReadFailed`]: the kind of the read error, so a caller
    /// that decompresses can tell a damaged stream (`InvalidData`) from a short one.
    pub io_kind: Option<std::io::ErrorKind>,
}

impl FormatError {
    fn new(code: Code, line: Option<u64>, detail: impl Into<String>) -> Self {
        FormatError {
            code,
            line,
            detail: detail.into(),
            io_kind: None,
        }
    }

    fn read(line: u64, e: &std::io::Error) -> Self {
        let code = if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Code::Truncated
        } else {
            Code::ReadFailed
        };
        FormatError {
            code,
            line: Some(line),
            detail: e.to_string(),
            io_kind: Some(e.kind()),
        }
    }
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(
                f,
                "{} at line {}: {}",
                self.code.as_str(),
                line,
                self.detail
            ),
            None => write!(f, "{}: {}", self.code.as_str(), self.detail),
        }
    }
}

impl std::error::Error for FormatError {}

// ─── Helpers ─────────────────────────────────────────────────────────────────────────────

/// Standard base64 with padding.
pub fn b64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Standard base64 with padding; `None` when `text` is not that.
pub fn b64_decode(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// Lower-case hex.
pub fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0x0f)] as char);
    }
    out
}

/// 64 hex digits (either case) as 32 bytes; `None` otherwise.
pub fn parse_hex32(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, pair) in bytes.chunks_exact(2).enumerate() {
        out[i] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

/// SHA-256 of `bytes`, lower-case hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// The exact bytes of one line: the JSON of `line` and `\n`.
pub fn encode_line(line: &Line) -> Vec<u8> {
    // Serialising these types cannot fail: every map key is a string and every value is
    // representable in JSON.
    let mut bytes = serde_json::to_vec(line).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// `YYYY-MM-DD` with a month 01..=12 and a day 01..=31.
fn is_date(text: &str) -> bool {
    let b = text.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if !(digits(0..4) && digits(5..7) && digits(8..10)) {
        return false;
    }
    let month = (b[5] - b'0') * 10 + (b[6] - b'0');
    let day = (b[8] - b'0') * 10 + (b[9] - b'0');
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

/// `YYYY-MM-DDTHH:MM:SS`, the date as [`is_date`], hours < 24, minutes and seconds < 60.
fn is_local_datetime(text: &str) -> bool {
    let b = text.as_bytes();
    if b.len() != 19 || !is_date(&text[..10]) || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return false;
    }
    let two = |i: usize| -> Option<u8> {
        if b[i].is_ascii_digit() && b[i + 1].is_ascii_digit() {
            Some((b[i] - b'0') * 10 + (b[i + 1] - b'0'))
        } else {
            None
        }
    };
    matches!((two(11), two(14), two(17)), (Some(h), Some(m), Some(s)) if h < 24 && m < 60 && s < 60)
}

/// An id the tax service gave: 1..=64 printable ASCII characters, no blanks.
fn is_id(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_ID_CHARS && text.bytes().all(|c| c.is_ascii_graphic())
}

fn chars_within(text: &str, min: usize, max: usize) -> bool {
    let n = text.chars().count();
    n >= min && n <= max
}

// ─── Rules ───────────────────────────────────────────────────────────────────────────────

impl Header {
    /// The header's own rules (the schema version included).
    pub fn check(&self) -> Result<(), (Code, String)> {
        if self.schema_version != SCHEMA_VERSION {
            return Err((
                Code::UnknownSchemaVersion,
                format!("this reader knows {SCHEMA_VERSION} only"),
            ));
        }
        let invalid = |what: &str| Err((Code::HeaderInvalid, what.to_string()));
        if !chars_within(&self.producer.name, 1, MAX_NAME_CHARS)
            || !chars_within(&self.producer.version, 1, MAX_NAME_CHARS)
        {
            return invalid("producer: name and version must be 1..=128 characters");
        }
        if !chars_within(&self.source_program, 1, MAX_NAME_CHARS) {
            return invalid("source_program must be 1..=128 characters");
        }
        if self.register_fn.is_empty()
            || self.register_fn.len() > MAX_REGISTER_DIGITS
            || !self.register_fn.bytes().all(|c| c.is_ascii_digit())
        {
            return invalid("register_fn must be 1..=20 ASCII digits");
        }
        if !is_date(&self.period.from) || !is_date(&self.period.to) {
            return invalid("period: from and to must be YYYY-MM-DD");
        }
        if self.period.from > self.period.to {
            return invalid("period: from is after to");
        }
        if let Some(anchor) = &self.anchor_content_sha256 {
            if parse_hex32(anchor).is_none() {
                return invalid("anchor_content_sha256 must be 64 hex digits or null");
            }
        }
        if let Some(name) = self.counts.keys().find(|k| Kind::from_name(k).is_none()) {
            return Err((
                Code::HeaderInvalid,
                format!("counts: {:?} is not a kind", bounded(name)),
            ));
        }
        if let Some(created_at) = &self.created_at {
            if !chars_within(created_at, 0, 64) {
                return invalid("created_at is longer than 64 characters");
            }
        }
        Ok(())
    }
}

/// The bytes a record carries, decoded by [`Record::check`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decoded {
    /// The signed original, as given.
    pub signed: Option<Vec<u8>>,
    /// The XML, as given.
    pub xml: Option<Vec<u8>>,
    /// The tax service's signed answer, as given.
    pub answer: Option<Vec<u8>>,
}

impl Record {
    /// The structural rules of one record of the file `header` heads (module docs), with its
    /// bytes decoded. What needs the document itself (its claims, its hash, its back-link,
    /// the signed content against the XML) is the gateway's to check.
    pub fn check(&self, header: &Header) -> Result<Decoded, (Code, String)> {
        let invalid = |what: String| Err((Code::RecordInvalid, what));
        if self.register_fn != header.register_fn {
            return Err((
                Code::WrongRegister,
                format!(
                    "the record is of register {}, the file of {}",
                    bounded(&self.register_fn),
                    header.register_fn
                ),
            ));
        }
        if !is_local_datetime(&self.issued_at) {
            return invalid("issued_at must be YYYY-MM-DDTHH:MM:SS".into());
        }
        let day = &self.issued_at[..10];
        if day < header.period.from.as_str() || day > header.period.to.as_str() {
            return Err((
                Code::OutsidePeriod,
                format!(
                    "issued on {day}, the file covers {}..{}",
                    header.period.from, header.period.to
                ),
            ));
        }
        if let Some(id) = &self.fiscal_id {
            if !is_id(id) {
                return invalid("fiscal_id must be 1..=64 printable ASCII characters".into());
            }
        }
        if self.status == Status::Issued
            && self.fiscal_id.is_none()
            && self.kind != Kind::CodeRequest
        {
            return invalid("fiscal_id is required on an ISSUED document".into());
        }
        match (&self.offline_code, self.issued_offline) {
            (Some(code), true) => {
                if !is_id(code) {
                    return invalid(
                        "offline_code must be 1..=64 printable ASCII characters".into(),
                    );
                }
                if self.status == Status::Issued
                    && self.fiscal_id.as_deref().is_some_and(|id| id != code)
                {
                    return invalid(
                        "fiscal_id of a document issued offline must be its offline_code".into(),
                    );
                }
            }
            (None, true) => return invalid("issued_offline needs offline_code".into()),
            (Some(_), false) => return invalid("offline_code without issued_offline".into()),
            (None, false) => {}
        }
        match (self.kind, self.z_number) {
            (Kind::ZReport, None) => return invalid("z_number is required on a Z_REPORT".into()),
            (Kind::ZReport, Some(_)) | (_, None) => {}
            (_, Some(_)) => return invalid("z_number on a document that is no Z_REPORT".into()),
        }
        if parse_hex32(&self.content_sha256).is_none() {
            return invalid("content_sha256 must be 64 hex digits".into());
        }
        if let Some(previous) = &self.previous_hash {
            if parse_hex32(previous).is_none() {
                return invalid("previous_hash must be 64 hex digits or null".into());
            }
        }
        let decode =
            |field: &str, text: &Option<String>| -> Result<Option<Vec<u8>>, (Code, String)> {
                match text {
                    None => Ok(None),
                    Some(t) => match b64_decode(t) {
                        Some(bytes) if !bytes.is_empty() => Ok(Some(bytes)),
                        Some(_) => Err((Code::RecordInvalid, format!("{field} is empty"))),
                        None => Err((
                            Code::RecordInvalid,
                            format!("{field} is not standard base64"),
                        )),
                    },
                }
            };
        let signed = decode("content.signed_b64", &self.content.signed_b64)?;
        let xml = decode("content.xml_b64", &self.content.xml_b64)?;
        if signed.is_none() && xml.is_none() {
            return invalid("content needs signed_b64 or xml_b64".into());
        }
        let answer = match &self.server_answer {
            None => None,
            Some(answer) => {
                let data = decode("server_answer.data_b64", &answer.data_b64)?;
                match (answer.kind, &data) {
                    (AnswerKind::SignedAnswer, None) => {
                        return invalid("server_answer SIGNED_ANSWER needs data_b64".into())
                    }
                    (AnswerKind::FiscalNumberOnly | AnswerKind::NoAnswer, Some(_)) => {
                        return invalid(format!(
                            "server_answer {} carries no data_b64",
                            answer.kind.as_str()
                        ))
                    }
                    (AnswerKind::FiscalNumberOnly, None) if self.fiscal_id.is_none() => {
                        return invalid("server_answer FISCAL_NUMBER_ONLY needs fiscal_id".into())
                    }
                    _ => {}
                }
                data
            }
        };
        for (field, value) in [
            ("shift_ref", &self.shift_ref),
            ("offline_session_ref", &self.offline_session_ref),
            ("source_record_id", &self.source_record_id),
        ] {
            if value
                .as_deref()
                .is_some_and(|v| !chars_within(v, 1, MAX_REF_CHARS))
            {
                return invalid(format!("{field} must be 1..=256 characters"));
            }
        }
        Ok(Decoded {
            signed,
            xml,
            answer,
        })
    }
}

/// A name from the file as it may be echoed: at most 32 characters, printable ASCII only.
fn bounded(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_graphic)
        .take(32)
        .collect()
}

/// What the end of the file must agree with: the count per kind and the newest non-voided
/// record's hash.
#[derive(Debug, Default)]
struct Tally {
    records: u64,
    counts: BTreeMap<String, u64>,
    tip: Option<String>,
}

impl Tally {
    fn add(&mut self, record: &Record) {
        self.records += 1;
        *self
            .counts
            .entry(record.kind.as_str().to_string())
            .or_default() += 1;
        if record.status != Status::Voided {
            self.tip = Some(record.content_sha256.to_ascii_lowercase());
        }
    }

    /// The header's claims against what was counted.
    fn agrees_with(&self, header: &Header) -> Result<(), (Code, String)> {
        let claimed: BTreeMap<&String, &u64> =
            header.counts.iter().filter(|(_, n)| **n > 0).collect();
        let counted: BTreeMap<&String, &u64> = self.counts.iter().collect();
        if claimed != counted {
            return Err((
                Code::CountsMismatch,
                format!("the header counts {claimed:?}, the records are {counted:?}"),
            ));
        }
        let anchor = header
            .anchor_content_sha256
            .as_ref()
            .map(|a| a.to_ascii_lowercase());
        if anchor != self.tip {
            return Err((
                Code::AnchorClaimMismatch,
                format!(
                    "the header names {}, the newest non-voided record is {}",
                    anchor.as_deref().unwrap_or("none"),
                    self.tip.as_deref().unwrap_or("none")
                ),
            ));
        }
        Ok(())
    }
}

// ─── Writer ──────────────────────────────────────────────────────────────────────────────

/// Writes a file's lines (not compressed: wrap `out` in a gzip encoder). Every line is checked
/// first, and the trailer is written only when the records agree with the header — so a
/// finished file is one the [`Reader`] accepts.
pub struct Writer<W: Write> {
    out: W,
    header: Header,
    hasher: Sha256,
    tally: Tally,
}

impl<W: Write> Writer<W> {
    pub fn new(mut out: W, header: Header) -> Result<Self, FormatError> {
        header
            .check()
            .map_err(|(code, detail)| FormatError::new(code, Some(1), detail))?;
        let bytes = encode_line(&Line::Header(Box::new(header.clone())));
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        out.write_all(&bytes)
            .map_err(|e| FormatError::new(Code::WriteFailed, Some(1), e.to_string()))?;
        Ok(Writer {
            out,
            header,
            hasher,
            tally: Tally::default(),
        })
    }

    pub fn record(&mut self, record: &Record) -> Result<(), FormatError> {
        let line = self.tally.records + 2;
        record
            .check(&self.header)
            .map_err(|(code, detail)| FormatError::new(code, Some(line), detail))?;
        let bytes = encode_line(&Line::Record(Box::new(record.clone())));
        if bytes.len() > MAX_LINE_BYTES {
            return Err(FormatError::new(
                Code::LineTooLong,
                Some(line),
                format!("{} bytes", bytes.len()),
            ));
        }
        self.hasher.update(&bytes);
        self.out
            .write_all(&bytes)
            .map_err(|e| FormatError::new(Code::WriteFailed, Some(line), e.to_string()))?;
        self.tally.add(record);
        Ok(())
    }

    /// Check the records against the header, write the trailer, give back `out`.
    pub fn finish(mut self) -> Result<W, FormatError> {
        let line = self.tally.records + 2;
        self.tally
            .agrees_with(&self.header)
            .map_err(|(code, detail)| FormatError::new(code, Some(line), detail))?;
        let trailer = Trailer {
            record_count: self.tally.records,
            lines_sha256: hex_lower(&self.hasher.finalize()),
        };
        self.out
            .write_all(&encode_line(&Line::Trailer(trailer)))
            .and_then(|()| self.out.flush())
            .map_err(|e| FormatError::new(Code::WriteFailed, Some(line), e.to_string()))?;
        Ok(self.out)
    }
}

// ─── Reader ──────────────────────────────────────────────────────────────────────────────

/// One record as read: its line, the record, its decoded bytes.
#[derive(Debug, Clone)]
pub struct ReadRecord {
    pub line: u64,
    pub record: Record,
    pub decoded: Decoded,
}

/// What the end of a fully read file said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub record_count: u64,
    pub lines_sha256: String,
}

/// Reads a file's lines (already decompressed) and refuses at the first thing wrong: the
/// header on [`Reader::open`], each record as [`Reader::next_record`] reaches it, and at the
/// end the trailer, the counts and the anchor claim. A caller that must not act on a file it
/// has not read to the end reads it all first.
pub struct Reader<R: BufRead> {
    input: R,
    header: Header,
    line: u64,
    hasher: Sha256,
    tally: Tally,
    summary: Option<Summary>,
    buf: Vec<u8>,
}

/// Read one line (with its `\n`, when it has one) into `buf`; `Ok(false)` at the end.
fn read_line<R: BufRead>(input: &mut R, buf: &mut Vec<u8>, line: u64) -> Result<bool, FormatError> {
    buf.clear();
    let n = input
        .by_ref()
        .take(MAX_LINE_BYTES as u64 + 1)
        .read_until(b'\n', buf)
        .map_err(|e| FormatError::read(line, &e))?;
    if n > MAX_LINE_BYTES {
        return Err(FormatError::new(
            Code::LineTooLong,
            Some(line),
            format!("longer than {MAX_LINE_BYTES} bytes"),
        ));
    }
    Ok(n > 0)
}

/// The JSON of a line, without its `\n`; refuses a carriage return.
fn json_of(buf: &[u8], line: u64) -> Result<&[u8], FormatError> {
    let json = buf.strip_suffix(b"\n").unwrap_or(buf);
    if json.ends_with(b"\r") {
        return Err(FormatError::new(
            Code::LineUnparseable,
            Some(line),
            "a line ends with a carriage return",
        ));
    }
    Ok(json)
}

impl<R: BufRead> Reader<R> {
    /// Read and check the header.
    pub fn open(mut input: R) -> Result<Self, FormatError> {
        let mut buf = Vec::new();
        if !read_line(&mut input, &mut buf, 1)? {
            return Err(FormatError::new(
                Code::Truncated,
                Some(1),
                "the file is empty",
            ));
        }
        if !buf.ends_with(b"\n") {
            return Err(FormatError::new(
                Code::Truncated,
                Some(1),
                "the file ends inside its header",
            ));
        }
        let json = json_of(&buf, 1)?;
        // The schema version first: a file of another version is refused as such, not for
        // a field this version does not know.
        let value: serde_json::Value = serde_json::from_slice(json).map_err(|e| {
            FormatError::new(Code::HeaderMissing, Some(1), format!("not JSON: {e}"))
        })?;
        let version = value
            .get("header")
            .and_then(|h| h.get("schema_version"))
            .ok_or_else(|| {
                FormatError::new(
                    Code::HeaderMissing,
                    Some(1),
                    "the first line is not a header with a schema_version",
                )
            })?;
        if version.as_str() != Some(SCHEMA_VERSION) {
            return Err(FormatError::new(
                Code::UnknownSchemaVersion,
                Some(1),
                format!(
                    "the file says {}, this reader knows {SCHEMA_VERSION} only",
                    bounded(&version.to_string())
                ),
            ));
        }
        let header = match serde_json::from_slice::<Line>(json) {
            Ok(Line::Header(header)) => *header,
            Ok(_) => {
                return Err(FormatError::new(
                    Code::HeaderMissing,
                    Some(1),
                    "the first line is not a header",
                ))
            }
            Err(e) => {
                return Err(FormatError::new(
                    Code::HeaderInvalid,
                    Some(1),
                    e.to_string(),
                ))
            }
        };
        header
            .check()
            .map_err(|(code, detail)| FormatError::new(code, Some(1), detail))?;
        let mut hasher = Sha256::new();
        hasher.update(&buf);
        Ok(Reader {
            input,
            header,
            line: 1,
            hasher,
            tally: Tally::default(),
            summary: None,
            buf,
        })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The next record, or `None` once the trailer is read and everything agreed.
    pub fn next_record(&mut self) -> Result<Option<ReadRecord>, FormatError> {
        if self.summary.is_some() {
            return Ok(None);
        }
        self.line += 1;
        let line = self.line;
        if !read_line(&mut self.input, &mut self.buf, line)? {
            return Err(FormatError::new(
                Code::Truncated,
                Some(line),
                "the file ends before its trailer",
            ));
        }
        let complete = self.buf.ends_with(b"\n");
        let json = json_of(&self.buf, line)?;
        let parsed: Line = match serde_json::from_slice(json) {
            Ok(parsed) => parsed,
            // A last line cut short is a file cut short.
            Err(_) if !complete => {
                return Err(FormatError::new(
                    Code::Truncated,
                    Some(line),
                    "the file ends inside a line",
                ))
            }
            Err(e) => {
                return Err(FormatError::new(
                    Code::LineUnparseable,
                    Some(line),
                    e.to_string(),
                ))
            }
        };
        match parsed {
            Line::Record(record) => {
                if !complete {
                    return Err(FormatError::new(
                        Code::Truncated,
                        Some(line),
                        "the file ends after a record, before its trailer",
                    ));
                }
                let decoded = record
                    .check(&self.header)
                    .map_err(|(code, detail)| FormatError::new(code, Some(line), detail))?;
                self.hasher.update(&self.buf);
                self.tally.add(&record);
                Ok(Some(ReadRecord {
                    line,
                    record: *record,
                    decoded,
                }))
            }
            Line::Trailer(trailer) => {
                self.finish(trailer, line)?;
                Ok(None)
            }
            Line::Header(_) => Err(FormatError::new(
                Code::LineUnparseable,
                Some(line),
                "a second header",
            )),
        }
    }

    fn finish(&mut self, trailer: Trailer, line: u64) -> Result<(), FormatError> {
        let computed = hex_lower(&self.hasher.clone().finalize());
        if trailer.record_count != self.tally.records {
            return Err(FormatError::new(
                Code::TrailerMismatch,
                Some(line),
                format!(
                    "the trailer counts {} records, the file has {}",
                    trailer.record_count, self.tally.records
                ),
            ));
        }
        if !trailer.lines_sha256.eq_ignore_ascii_case(&computed) {
            return Err(FormatError::new(
                Code::TrailerMismatch,
                Some(line),
                format!(
                    "the trailer's hash is {}, the lines hash to {computed}",
                    bounded(&trailer.lines_sha256)
                ),
            ));
        }
        // Nothing may follow.
        let mut rest = [0u8; 1];
        match self.input.read(&mut rest) {
            Ok(0) => {}
            Ok(_) => {
                return Err(FormatError::new(
                    Code::DataAfterTrailer,
                    Some(line + 1),
                    "bytes follow the trailer",
                ))
            }
            Err(e) => return Err(FormatError::read(line + 1, &e)),
        }
        self.tally
            .agrees_with(&self.header)
            .map_err(|(code, detail)| FormatError::new(code, Some(line), detail))?;
        self.summary = Some(Summary {
            record_count: trailer.record_count,
            lines_sha256: computed,
        });
        Ok(())
    }

    /// The trailer's figures, once the whole file was read and agreed.
    pub fn summary(&self) -> Option<&Summary> {
        self.summary.as_ref()
    }

    /// The input, for a caller that must see it to its end (a hash over the raw file).
    pub fn into_inner(self) -> R {
        self.input
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header {
            schema_version: SCHEMA_VERSION.into(),
            producer: Producer {
                name: "fixture".into(),
                version: "1".into(),
            },
            source_program: "invented-program".into(),
            register_fn: "8000000001".into(),
            period: Period {
                from: "2026-11-02".into(),
                to: "2026-11-03".into(),
            },
            anchor_content_sha256: Some(sha256_hex(b"two")),
            counts: [("SALE".to_string(), 2)].into_iter().collect(),
            created_at: None,
        }
    }

    fn record(xml: &[u8], previous: Option<&[u8]>, fiscal_id: &str) -> Record {
        Record {
            register_fn: "8000000001".into(),
            kind: Kind::Sale,
            status: Status::Issued,
            issued_at: "2026-11-02T10:00:00".into(),
            fiscal_id: Some(fiscal_id.into()),
            issued_offline: false,
            offline_code: None,
            local_number: Some(1),
            z_number: None,
            total_kop: Some(100),
            content: Content {
                signed_b64: None,
                xml_b64: Some(b64_encode(xml)),
            },
            content_sha256: sha256_hex(xml),
            previous_hash: previous.map(sha256_hex),
            server_answer: None,
            shift_ref: None,
            offline_session_ref: None,
            source_record_id: Some("17".into()),
            extras: None,
        }
    }

    fn file() -> Vec<u8> {
        let mut w = Writer::new(Vec::new(), header()).unwrap();
        w.record(&record(b"one", None, "1")).unwrap();
        w.record(&record(b"two", Some(b"one"), "2")).unwrap();
        w.finish().unwrap()
    }

    fn read_all(bytes: &[u8]) -> Result<(Vec<ReadRecord>, Summary), FormatError> {
        let mut r = Reader::open(bytes)?;
        let mut out = Vec::new();
        while let Some(rec) = r.next_record()? {
            out.push(rec);
        }
        let summary = r.summary().cloned().expect("summary");
        Ok((out, summary))
    }

    fn code_of(bytes: &[u8]) -> Code {
        read_all(bytes).expect_err("refused").code
    }

    #[test]
    fn written_file_reads_back() {
        let (records, summary) = read_all(&file()).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].line, 3);
        assert_eq!(records[0].decoded.xml.as_deref(), Some(&b"one"[..]));
        assert_eq!(summary.record_count, 2);
    }

    #[test]
    fn unknown_schema_version_is_refused_first() {
        let text = String::from_utf8(file()).unwrap();
        let changed = text.replacen(SCHEMA_VERSION, "prro-archive/2", 1);
        // A field this version does not know beside it: the version still decides.
        let changed = changed.replacen("\"producer\"", "\"later_field\":1,\"producer\"", 1);
        assert_eq!(code_of(changed.as_bytes()), Code::UnknownSchemaVersion);
    }

    #[test]
    fn trailer_hash_and_count_are_checked() {
        let text = String::from_utf8(file()).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        let tampered = lines[1].replacen("\"17\"", "\"18\"", 1);
        lines[1] = &tampered;
        let joined = lines.join("\n") + "\n";
        assert_eq!(code_of(joined.as_bytes()), Code::TrailerMismatch);
    }

    #[test]
    fn truncation_anywhere_is_truncated() {
        let bytes = file();
        let trailer_start = bytes[..bytes.len() - 1]
            .iter()
            .rposition(|b| *b == b'\n')
            .unwrap()
            + 1;
        // Cut at the end of the last record, and inside it.
        assert_eq!(code_of(&bytes[..trailer_start]), Code::Truncated);
        assert_eq!(code_of(&bytes[..trailer_start - 10]), Code::Truncated);
        // The trailer without its final newline is complete.
        assert!(read_all(&bytes[..bytes.len() - 1]).is_ok());
    }

    #[test]
    fn data_after_trailer_is_refused() {
        let mut bytes = file();
        bytes.extend_from_slice(b"\n");
        assert_eq!(code_of(&bytes), Code::DataAfterTrailer);
    }

    #[test]
    fn unknown_field_in_a_record_is_unparseable() {
        let text = String::from_utf8(file()).unwrap();
        let changed = text.replacen("\"kind\":\"SALE\"", "\"kind\":\"SALE\",\"colour\":1", 1);
        assert_eq!(code_of(changed.as_bytes()), Code::LineUnparseable);
    }

    #[test]
    fn writer_refuses_counts_that_disagree() {
        let mut h = header();
        h.counts.insert("RETURN".into(), 1);
        let mut w = Writer::new(Vec::new(), h).unwrap();
        w.record(&record(b"one", None, "1")).unwrap();
        w.record(&record(b"two", Some(b"one"), "2")).unwrap();
        assert_eq!(w.finish().unwrap_err().code, Code::CountsMismatch);
    }

    #[test]
    fn record_rules() {
        let h = header();
        let mut r = record(b"one", None, "1");
        r.fiscal_id = None;
        assert_eq!(r.check(&h).unwrap_err().0, Code::RecordInvalid);
        let mut r = record(b"one", None, "1");
        r.register_fn = "8000000002".into();
        assert_eq!(r.check(&h).unwrap_err().0, Code::WrongRegister);
        let mut r = record(b"one", None, "1");
        r.issued_at = "2026-11-04T10:00:00".into();
        assert_eq!(r.check(&h).unwrap_err().0, Code::OutsidePeriod);
        let mut r = record(b"one", None, "1");
        r.issued_offline = true;
        r.offline_code = Some("2".into());
        assert_eq!(r.check(&h).unwrap_err().0, Code::RecordInvalid);
        r.fiscal_id = Some("2".into());
        assert!(r.check(&h).is_ok());
        let mut r = record(b"one", None, "1");
        r.content.xml_b64 = Some("!!".into());
        assert_eq!(r.check(&h).unwrap_err().0, Code::RecordInvalid);
        let mut r = record(b"one", None, "1");
        r.z_number = Some(3);
        assert_eq!(r.check(&h).unwrap_err().0, Code::RecordInvalid);
    }

    #[test]
    fn kinds_from_state_codes() {
        assert_eq!(Kind::from_state_codes(Some("0"), false), Some(Kind::Sale));
        assert_eq!(
            Kind::from_state_codes(Some("108"), false),
            Some(Kind::ShiftOpen)
        );
        assert_eq!(Kind::from_state_codes(None, true), Some(Kind::ZReport));
        assert_eq!(Kind::from_state_codes(Some("5"), false), Some(Kind::Other));
        assert_eq!(Kind::from_state_codes(None, false), None);
        for k in Kind::ALL {
            assert_eq!(Kind::from_name(k.as_str()), Some(k));
            let json = serde_json::to_string(&k).unwrap();
            assert_eq!(json, format!("\"{}\"", k.as_str()));
        }
    }

    #[test]
    fn hex_round_trip() {
        let h = sha256_hex(b"x");
        assert_eq!(hex_lower(&parse_hex32(&h).unwrap()), h);
        assert_eq!(parse_hex32(&h.to_uppercase()), parse_hex32(&h));
        assert!(parse_hex32("zz").is_none());
    }
}
