//! Archive test support: an INVENTED register history as an exchange file (`prro-archive/1`).
//!
//! Every document is built with the gateway's own XML builder (`prro::xml`) — the state's
//! document format — and signed with the suite's deterministic TEST signer (an attached CMS
//! over the committed self-signed test certificate with a stubbed signature value; no key
//! material): `tests/invariant_fuzzer/attached_crypto.rs`. Documents are chained through
//! `<MAC>` exactly as a register chains them. Demo register numbers, invented sums, fiscal
//! numbers, offline codes, times and names; nothing real.
//!
//! [`history`]: three shifts on three days — an online day closed by a Z, a day with an
//! offline session (BEGIN, a sale, a return, END) between online sales, and a day with a
//! voided record — 19 records, 18 issued.

#![allow(dead_code)]

#[path = "../invariant_fuzzer/attached_crypto.rs"]
pub mod attached_crypto;

use std::path::{Path, PathBuf};

use prro::xml::{
    build_canonical_xml, CanonicalDoc, CheckItem, CheckPayload, CheckPayment, DocumentHeader,
    OfflineSessionBoundaryPayload, ServiceCheckPayload, ShiftOpenPayload, ZReportCheckCount,
    ZReportPayload, ZReportPaymentSum,
};
use prro_archive_contract::{
    b64_encode, encode_line, hex_lower, sha256_hex, AnswerKind, Content, Header, Kind, Line,
    Period, Producer, Record, ServerAnswer, Status, Trailer, Writer, SCHEMA_VERSION,
};
use sha2::{Digest, Sha256};

use attached_crypto::attached_cms;

/// The demo register the history is of.
pub const REGISTER: &str = "8000000001";
/// Another demo register.
pub const OTHER_REGISTER: &str = "8000000002";
/// The source program, as an opaque string.
pub const SOURCE_PROGRAM: &str = "invented-source-program 3.1";
/// What the first document names: the history before the file.
pub const BEFORE_THE_FILE: [u8; 32] = [0x11; 32];

/// `2026-11-02T08:00:00` → `20261102080000`.
fn ts(local: &str) -> String {
    local.chars().filter(char::is_ascii_digit).collect()
}

/// Builds a chained history of one register.
pub struct ChainBuilder {
    register: String,
    tip: Option<[u8; 32]>,
    lnd: u32,
    z_next: u32,
    next_id: u32,
    shift: u32,
    sells: u32,
    returns: u32,
    cash_in: i64,
    cash_out: i64,
    seq: u64,
    /// `false`: the documents' XML alone, unsigned (a cheap first pass of a large file).
    pub sign: bool,
    pub records: Vec<Record>,
}

/// One document to add.
struct Doc {
    kind: Kind,
    at: String,
    offline_code: Option<String>,
    status: Status,
    total_kop: Option<i64>,
    z_number: Option<u64>,
}

impl ChainBuilder {
    pub fn new(register: &str, starts_after: Option<[u8; 32]>) -> Self {
        ChainBuilder {
            register: register.into(),
            tip: starts_after,
            lnd: 0,
            z_next: 1,
            next_id: 1001,
            shift: 0,
            sells: 0,
            returns: 0,
            cash_in: 0,
            cash_out: 0,
            seq: 0,
            sign: true,
            records: Vec::new(),
        }
    }

    fn header(&self, at: &str, z_number: u32, mac_id: Option<&str>) -> DocumentHeader {
        let mut h = DocumentHeader::with_defaults(
            self.register.clone(),
            "1234567890",
            z_number,
            ts(at),
            self.tip.map(|t| hex_lower(&t)).unwrap_or_default(),
        );
        h.mac_id = mac_id.map(str::to_string);
        h
    }

    fn check(&self, header: DocumentHeader, local_number: u32, sum: i64) -> CheckPayload {
        CheckPayload {
            header,
            local_number,
            items: vec![CheckItem {
                code: "1".into(),
                name: "Invented item".into(),
                price: sum,
                quantity: 1000,
                sum,
                ..Default::default()
            }],
            payments: vec![CheckPayment {
                name: "CASH".into(),
                sum,
                type_code: "0".into(),
                ..Default::default()
            }],
            total_sum: sum,
            check_level_adjustments: vec![],
            header_lines: vec![],
            footer_lines: vec![],
            tax_summaries: vec![],
        }
    }

    fn add(&mut self, doc: Doc) -> &mut Record {
        let local = match doc.kind {
            Kind::ShiftOpen => 0,
            _ => {
                self.lnd += 1;
                self.lnd
            }
        };
        let zn = doc.z_number.unwrap_or(0) as u32;
        let header = self.header(&doc.at, zn, doc.offline_code.as_deref());
        let sum = doc.total_kop.unwrap_or(0);
        let canonical = match doc.kind {
            Kind::ShiftOpen => CanonicalDoc::ShiftOpen(ShiftOpenPayload {
                header,
                opening_sum: 0,
            }),
            Kind::Sale => CanonicalDoc::Sell(self.check(header, local, sum)),
            Kind::Return => CanonicalDoc::Return(self.check(header, local, sum)),
            Kind::Service => CanonicalDoc::ServiceIn(ServiceCheckPayload {
                header,
                local_number: local,
                amount_kop: sum,
            }),
            Kind::OfflineBegin => {
                CanonicalDoc::OfflineSessionBegin(OfflineSessionBoundaryPayload {
                    header,
                    local_number: local,
                })
            }
            Kind::OfflineEnd => CanonicalDoc::OfflineSessionEnd(OfflineSessionBoundaryPayload {
                header,
                local_number: local,
            }),
            Kind::ZReport => CanonicalDoc::ZReport(ZReportPayload {
                header,
                local_number: local,
                tax_summaries: vec![],
                payments: vec![ZReportPaymentSum {
                    name: "CASH".into(),
                    sum_in: self.cash_in,
                    sum_out: self.cash_out,
                    type_code: "0".into(),
                }],
                service_sums: vec![],
                check_count: ZReportCheckCount {
                    sell_count: self.sells,
                    return_count: self.returns,
                },
                epz: None,
            }),
            other => panic!("the fixture does not build {other:?}"),
        };
        let xml = build_canonical_xml(&canonical).expect("the builder builds an invented document");
        let hash: [u8; 32] = Sha256::digest(&xml).into();
        let issued = doc.status == Status::Issued;
        let fiscal_id = if issued {
            Some(doc.offline_code.clone().unwrap_or_else(|| {
                self.next_id += 1;
                format!("TEST-{}", self.next_id)
            }))
        } else {
            None
        };
        let answer = format!("invented answer for {}", hex_lower(&hash));
        let server_answer = match (doc.kind, &doc.offline_code, issued) {
            (_, _, false) => None,
            (Kind::ZReport, _, _) | (_, Some(_), _) => Some(ServerAnswer {
                kind: AnswerKind::SignedAnswer,
                data_b64: Some(b64_encode(&if self.sign {
                    attached_cms(answer.as_bytes())
                } else {
                    answer.into_bytes()
                })),
            }),
            _ => Some(ServerAnswer {
                kind: AnswerKind::FiscalNumberOnly,
                data_b64: None,
            }),
        };
        self.seq += 1;
        let content = if self.sign {
            Content {
                signed_b64: Some(b64_encode(&attached_cms(&xml))),
                xml_b64: None,
            }
        } else {
            Content {
                signed_b64: None,
                xml_b64: Some(b64_encode(&xml)),
            }
        };
        let record = Record {
            register_fn: self.register.clone(),
            kind: doc.kind,
            status: doc.status,
            issued_at: doc.at.clone(),
            fiscal_id,
            issued_offline: doc.offline_code.is_some(),
            offline_code: doc.offline_code.clone(),
            local_number: Some(u64::from(local)),
            z_number: doc.z_number,
            total_kop: doc.total_kop,
            content,
            content_sha256: hex_lower(&hash),
            previous_hash: self.tip.map(|t| hex_lower(&t)),
            server_answer,
            shift_ref: Some(format!("shift-{}", self.shift)),
            offline_session_ref: doc.offline_code.as_ref().map(|_| "session-1".to_string()),
            source_record_id: Some(self.seq.to_string()),
            extras: (doc.kind == Kind::Sale)
                .then(|| serde_json::json!({"lines": ["Invented item x1"]})),
        };
        if issued {
            self.tip = Some(hash);
            match doc.kind {
                Kind::Sale => {
                    self.sells += 1;
                    self.cash_in += sum;
                }
                Kind::Return => {
                    self.returns += 1;
                    self.cash_out += sum;
                }
                _ => {}
            }
        }
        self.records.push(record);
        self.records.last_mut().unwrap()
    }

    pub fn shift_open(&mut self, at: &str) -> &mut Self {
        self.shift += 1;
        self.sells = 0;
        self.returns = 0;
        self.cash_in = 0;
        self.cash_out = 0;
        self.add(Doc {
            kind: Kind::ShiftOpen,
            at: at.to_string(),
            offline_code: None,
            status: Status::Issued,
            total_kop: None,
            z_number: None,
        });
        self
    }

    pub fn doc(&mut self, kind: Kind, at: &str, sum: i64) -> &mut Self {
        self.add(Doc {
            kind,
            at: at.to_string(),
            offline_code: None,
            status: Status::Issued,
            total_kop: Some(sum),
            z_number: None,
        });
        self
    }

    pub fn offline(&mut self, kind: Kind, at: &str, code: &str, sum: Option<i64>) -> &mut Self {
        self.add(Doc {
            kind,
            at: at.to_string(),
            offline_code: Some(code.into()),
            status: Status::Issued,
            total_kop: sum,
            z_number: None,
        });
        self
    }

    pub fn voided_sale(&mut self, at: &str, sum: i64) -> &mut Self {
        self.add(Doc {
            kind: Kind::Sale,
            at: at.to_string(),
            offline_code: None,
            status: Status::Voided,
            total_kop: Some(sum),
            z_number: None,
        });
        self
    }

    pub fn z(&mut self, at: &str) -> &mut Self {
        let n = self.z_next;
        self.z_next += 1;
        self.add(Doc {
            kind: Kind::ZReport,
            at: at.to_string(),
            offline_code: None,
            status: Status::Issued,
            total_kop: None,
            z_number: Some(u64::from(n)),
        });
        self
    }

    pub fn tip(&self) -> Option<[u8; 32]> {
        self.tip
    }
}

/// An exchange file's content: its header and records.
#[derive(Clone)]
pub struct Fixture {
    pub header: Header,
    pub records: Vec<Record>,
}

/// The header that agrees with `records` (period, counts, anchor).
pub fn header_for(register: &str, records: &[Record]) -> Header {
    let mut counts = std::collections::BTreeMap::new();
    for r in records {
        *counts.entry(r.kind.as_str().to_string()).or_insert(0u64) += 1;
    }
    let days: Vec<&str> = records.iter().map(|r| &r.issued_at[..10]).collect();
    Header {
        schema_version: SCHEMA_VERSION.into(),
        producer: Producer {
            name: "prro-archive-fixtures".into(),
            version: "1".into(),
        },
        source_program: SOURCE_PROGRAM.into(),
        register_fn: register.into(),
        period: Period {
            from: days.iter().min().copied().unwrap_or("2026-11-02").into(),
            to: days.iter().max().copied().unwrap_or("2026-11-02").into(),
        },
        anchor_content_sha256: records
            .iter()
            .rev()
            .find(|r| r.status != Status::Voided)
            .map(|r| r.content_sha256.clone()),
        counts,
        created_at: Some("2026-12-15T10:00:00Z".into()),
    }
}

impl Fixture {
    pub fn of(records: Vec<Record>) -> Fixture {
        let register = records
            .first()
            .map_or(REGISTER.to_string(), |r| r.register_fn.clone());
        Fixture {
            header: header_for(&register, &records),
            records,
        }
    }

    /// The decompressed JSON Lines (the same bytes the writer compresses).
    pub fn jsonl(&self) -> Vec<u8> {
        raw_jsonl(&self.header, &self.records, None)
    }

    /// The exchange file, through the format's own writer (which checks every line and
    /// compresses).
    pub fn gz(&self) -> Vec<u8> {
        let mut w = Writer::new(Vec::new(), self.header.clone()).expect("header");
        for r in &self.records {
            w.record(r).expect("record");
        }
        w.finish().expect("trailer")
    }

    /// Write the exchange file into `dir`.
    pub fn write(&self, dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, self.gz()).expect("write the exchange file");
        path
    }
}

/// JSON Lines written WITHOUT the writer's checks — for files the reader must refuse. The
/// trailer is the correct one unless `trailer` is given.
pub fn raw_jsonl(header: &Header, records: &[Record], trailer: Option<Trailer>) -> Vec<u8> {
    let mut out = encode_line(&Line::Header(Box::new(header.clone())));
    for r in records {
        out.extend(encode_line(&Line::Record(Box::new(r.clone()))));
    }
    let trailer = trailer.unwrap_or_else(|| Trailer {
        record_count: records.len() as u64,
        lines_sha256: sha256_hex(&out),
    });
    out.extend(encode_line(&Line::Trailer(trailer)));
    out
}

/// One gzip member of `bytes` — for files written WITHOUT the format's writer.
pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(bytes).expect("compress");
    e.finish().expect("compress")
}

/// The standard invented history (module docs).
pub fn history_builder() -> ChainBuilder {
    let mut b = ChainBuilder::new(REGISTER, Some(BEFORE_THE_FILE));
    // Day 1: online, closed by a Z.
    b.shift_open("2026-11-02T08:00:00")
        .doc(Kind::Sale, "2026-11-02T09:10:00", 15000)
        .doc(Kind::Sale, "2026-11-02T10:20:00", 2550)
        .doc(Kind::Return, "2026-11-02T11:00:00", 2550)
        .doc(Kind::Service, "2026-11-02T12:00:00", 50000)
        .z("2026-11-02T20:00:00");
    // Day 2: an offline session between online sales.
    b.shift_open("2026-11-03T08:00:00")
        .doc(Kind::Sale, "2026-11-03T09:00:00", 1200)
        .offline(Kind::OfflineBegin, "2026-11-03T10:00:00", "OFF-31-1", None)
        .offline(Kind::Sale, "2026-11-03T10:05:00", "OFF-31-2", Some(3300))
        .offline(Kind::Return, "2026-11-03T10:10:00", "OFF-31-3", Some(300))
        .offline(Kind::OfflineEnd, "2026-11-03T10:30:00", "OFF-31-4", None)
        .doc(Kind::Sale, "2026-11-03T11:00:00", 4500)
        .z("2026-11-03T20:00:00");
    // Day 3: a voided record beside the chain.
    b.shift_open("2026-11-04T08:00:00")
        .doc(Kind::Sale, "2026-11-04T09:00:00", 700)
        .voided_sale("2026-11-04T09:30:00", 999)
        .doc(Kind::Sale, "2026-11-04T10:00:00", 800)
        .z("2026-11-04T20:00:00");
    b
}

pub fn history() -> Fixture {
    Fixture::of(history_builder().records)
}

/// The hash a record claims.
pub fn hash_of(record: &Record) -> [u8; 32] {
    prro_archive_contract::parse_hex32(&record.content_sha256).unwrap()
}

/// A record's signed bytes, decoded.
pub fn signed_of(record: &Record) -> Vec<u8> {
    prro_archive_contract::b64_decode(record.content.signed_b64.as_deref().unwrap()).unwrap()
}

/// The XML inside a record's signed bytes.
pub fn xml_of(record: &Record) -> Vec<u8> {
    prro_crypto::cms::signed_data::extract_econtent(&signed_of(record)).unwrap()
}

/// The record with one byte of its document changed inside the signed bytes (in the first
/// occurrence of `needle`, which the document must contain); every claim left as it was.
pub fn with_flipped_byte(record: &Record, needle: &[u8]) -> Record {
    let mut signed = signed_of(record);
    let at = signed
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("the document contains the needle");
    signed[at + needle.len() - 1] ^= 0x01;
    let mut r = record.clone();
    r.content.signed_b64 = Some(b64_encode(&signed));
    r
}

/// A sale of `register` that names `previous` — for a record of the wrong register.
pub fn sale_of(register: &str, previous: Option<[u8; 32]>, at: &'static str) -> Record {
    let mut b = ChainBuilder::new(register, previous);
    b.doc(Kind::Sale, at, 4200);
    b.records.remove(0)
}

/// The answer bytes a record carries, decoded.
pub fn answer_of(record: &Record) -> Option<Vec<u8>> {
    record
        .server_answer
        .as_ref()
        .and_then(|a| a.data_b64.as_deref())
        .map(|d| prro_archive_contract::b64_decode(d).unwrap())
}

/// A long invented history of [`REGISTER`] — at least `docs` documents, a day at a time: a
/// shift open, 200 sales, every seventh day an offline session (BEGIN, three sales, END), a Z
/// — handed to `sink` one by one (nothing of it is kept). `sign: false` gives the XML alone
/// (a cheap first pass for the header's counts and tip). The same `docs` gives the same
/// documents either way. Returns how many.
pub fn long_history(docs: usize, sign: bool, mut sink: impl FnMut(Record)) -> usize {
    let mut b = ChainBuilder::new(REGISTER, Some(BEFORE_THE_FILE));
    b.sign = sign;
    let mut day = chrono::NaiveDate::from_ymd_opt(2015, 1, 1).unwrap();
    let mut n = 0;
    let mut index = 0u32;
    while n < docs {
        let d = day.format("%Y-%m-%d").to_string();
        b.shift_open(&format!("{d}T08:00:00"));
        for i in 0..200u32 {
            let at = format!("{d}T{:02}:{:02}:{:02}", 9 + i / 60, i % 60, 0);
            b.doc(Kind::Sale, &at, 1000 + i64::from(i));
        }
        if index.is_multiple_of(7) {
            let code = |k: u32| format!("OFF-{index}-{k}");
            b.offline(Kind::OfflineBegin, &format!("{d}T13:00:00"), &code(1), None);
            for k in 0..3u32 {
                let at = format!("{d}T13:0{}:00", k + 1);
                b.offline(Kind::Sale, &at, &code(k + 2), Some(500));
            }
            b.offline(Kind::OfflineEnd, &format!("{d}T13:30:00"), &code(5), None);
        }
        b.z(&format!("{d}T20:00:00"));
        for record in b.records.drain(..) {
            sink(record);
            n += 1;
        }
        day = day.succ_opt().unwrap();
        index += 1;
    }
    n
}
