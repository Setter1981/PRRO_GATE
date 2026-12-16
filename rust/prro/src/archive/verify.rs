//! The checks an exchange file passes before anything of it is archived: each record against
//! its own document, and the chain of back-links across the file.
//!
//! **One record** ([`verify_record`]): a record that says "not yet delivered" refuses the whole
//! file; the signed original, when given, must be an attached signature whose content is the
//! XML (byte for byte, when both are given); `content_sha256` is recomputed; the document is
//! read in the state's format ([`super::content`]) and every claim it can confirm — register,
//! kind, signed time, Z number, offline flag and code, local number, total, back-link — must
//! agree. A claim the document cannot confirm (a total on a document that has none) is not
//! stored and is counted. The signature itself is NOT checked yet: that plugs in here, on the
//! signed bytes, when the gateway has a verifier for signed documents (later slice).
//!
//! **The chain** ([`walk`]): the records not `VOIDED` are the spine, in file order. Each
//! names the one before it (`previous_hash`), or:
//! * it names a document the file does not carry — a GAP: accepted, counted, stored and
//!   shown, never hidden (a dropped record, a request for offline codes the source kept no
//!   copy of);
//! * it names no document at all after the first — a gap of kind `CHAIN_RESTART`;
//! * it names a voided record — a gap of kind `VOIDED_LINK`;
//! * it names another record of the spine — REFUSED (`OUT_OF_ORDER`): the file's order is
//!   not the chain's;
//! * two of them name the same document — REFUSED (`CHAIN_FORK`).
//!
//! A voided record (signed, never issued) stands beside the spine: the next issued document
//! names what the voided one named. The same document twice in a file is refused
//! (`DUPLICATE_IN_FILE`), and so is one fiscal number on two different documents
//! (`DUPLICATE_FISCAL_ID_IN_FILE`).

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use prro_archive_contract::{hex_lower, parse_hex32, ReadRecord, Record, Status};
use sha2::{Digest, Sha256};

use super::content::{read_document, DocFacts};
use super::Refusal;

/// A record that passed [`verify_record`].
#[derive(Debug, Clone)]
pub struct Verified {
    pub line: u64,
    pub record: Record,
    pub facts: DocFacts,
    pub content_sha256: [u8; 32],
    /// The signed original, as given.
    pub signed: Option<Vec<u8>>,
    /// The XML, as given (`None` when only the signed original was).
    pub xml: Option<Vec<u8>>,
    pub answer: Option<Vec<u8>>,
    /// Claims the document could not confirm (not stored).
    pub unchecked_claims: u32,
}

impl Verified {
    pub fn voided(&self) -> bool {
        self.record.status == Status::Voided
    }

    /// The total as stored: only what the document itself says.
    pub fn total_kop(&self) -> Option<i64> {
        self.facts.total_kop
    }
}

fn claim(line: u64, field: &str, record: String, content: String) -> Refusal {
    Refusal::at(
        "CLAIM_MISMATCH",
        line,
        format!("{field}: the record says {record}, the document says {content}"),
    )
}

fn shown<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "none".to_string(), |v| v.to_string())
}

/// Check one record (module docs).
pub fn verify_record(register_fn: &str, read: ReadRecord) -> Result<Verified, Refusal> {
    let ReadRecord {
        line,
        record,
        decoded,
    } = read;
    if record.status == Status::Undelivered {
        return Err(Refusal::at(
            "UNDELIVERED_RECORD",
            line,
            "a document issued offline is not yet delivered to the tax service: the register \
             is not ready to be archived (deliver it in the program that issued it, then \
             export again)",
        ));
    }
    let content: Vec<u8> = match (&decoded.signed, &decoded.xml) {
        (Some(signed), xml) => {
            let inner = prro_crypto::cms::signed_data::extract_econtent(signed).map_err(|_| {
                Refusal::at(
                    "SIGNED_UNREADABLE",
                    line,
                    "the signed original is not an attached signature with content",
                )
            })?;
            if let Some(xml) = xml {
                if *xml != inner {
                    return Err(Refusal::at(
                        "SIGNED_CONTENT_MISMATCH",
                        line,
                        format!(
                            "the signed content ({} bytes, sha256 {}) is not the XML ({} bytes, \
                             sha256 {})",
                            inner.len(),
                            hex_lower(&Sha256::digest(&inner)),
                            xml.len(),
                            hex_lower(&Sha256::digest(xml))
                        ),
                    ));
                }
            }
            inner
        }
        (None, Some(xml)) => xml.clone(),
        // `Record::check` refuses a record without either.
        (None, None) => return Err(Refusal::at("RECORD_INVALID", line, "no content")),
    };
    let content_sha256: [u8; 32] = Sha256::digest(&content).into();
    let claimed = parse_hex32(&record.content_sha256)
        .ok_or_else(|| Refusal::at("RECORD_INVALID", line, "content_sha256"))?;
    if claimed != content_sha256 {
        return Err(Refusal::at(
            "CONTENT_HASH_MISMATCH",
            line,
            format!(
                "the record says {}, the document hashes to {}",
                hex_lower(&claimed),
                hex_lower(&content_sha256)
            ),
        ));
    }
    let facts = read_document(&content)
        .map_err(|why| Refusal::at("CONTENT_UNREADABLE", line, why.to_string()))?;
    if facts.register_fn != register_fn {
        return Err(Refusal::at(
            "WRONG_REGISTER",
            line,
            format!(
                "the document is of register {}, the file of {register_fn}",
                super::bounded(&facts.register_fn)
            ),
        ));
    }
    if record.kind != facts.kind {
        return Err(claim(
            line,
            "kind",
            record.kind.as_str().into(),
            facts.kind.as_str().into(),
        ));
    }
    let issued_at = NaiveDateTime::parse_from_str(&record.issued_at, "%Y-%m-%dT%H:%M:%S")
        .map_err(|_| Refusal::at("RECORD_INVALID", line, "issued_at is not a valid time"))?;
    if issued_at != facts.issued_at {
        return Err(claim(
            line,
            "issued_at",
            record.issued_at.clone(),
            facts.issued_at.format("%Y-%m-%dT%H:%M:%S").to_string(),
        ));
    }
    if record.z_number != facts.z_number.map(u64::from) {
        return Err(claim(
            line,
            "z_number",
            shown(record.z_number),
            shown(facts.z_number),
        ));
    }
    if record.issued_offline != facts.offline_code.is_some() {
        return Err(claim(
            line,
            "issued_offline",
            record.issued_offline.to_string(),
            facts.offline_code.is_some().to_string(),
        ));
    }
    if record.offline_code != facts.offline_code {
        return Err(claim(
            line,
            "offline_code",
            shown(record.offline_code.as_deref().map(super::bounded)),
            shown(facts.offline_code.as_deref().map(super::bounded)),
        ));
    }
    let mut unchecked_claims = 0;
    match (record.local_number, facts.local_number) {
        (Some(claimed), Some(found)) if claimed != u64::from(found) => {
            return Err(claim(
                line,
                "local_number",
                claimed.to_string(),
                found.to_string(),
            ))
        }
        (Some(_), None) => unchecked_claims += 1,
        _ => {}
    }
    match (record.total_kop, facts.total_kop) {
        (Some(claimed), Some(found)) if claimed != found => {
            return Err(claim(
                line,
                "total_kop",
                claimed.to_string(),
                found.to_string(),
            ))
        }
        (Some(_), None) => unchecked_claims += 1,
        _ => {}
    }
    let claimed_previous = match &record.previous_hash {
        None => None,
        Some(text) => Some(
            parse_hex32(text)
                .ok_or_else(|| Refusal::at("RECORD_INVALID", line, "previous_hash"))?,
        ),
    };
    if claimed_previous != facts.previous_hash {
        return Err(Refusal::at(
            "PREVIOUS_HASH_MISMATCH",
            line,
            format!(
                "the record says {}, the document's <MAC> names {}",
                shown(claimed_previous.map(|h| hex_lower(&h))),
                shown(facts.previous_hash.map(|h| hex_lower(&h)))
            ),
        ));
    }
    Ok(Verified {
        line,
        record,
        facts,
        content_sha256,
        xml: decoded.xml,
        signed: decoded.signed,
        answer: decoded.answer,
        unchecked_claims,
    })
}

/// One record's place in the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub line: u64,
    pub hash: [u8; 32],
    pub previous: Option<[u8; 32]>,
    pub voided: bool,
}

/// Why a record's back-link does not name the record before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapKind {
    /// It names a document the file does not carry.
    Missing,
    /// It names no document, after the first.
    ChainRestart,
    /// It names a voided record.
    VoidedLink,
}

impl GapKind {
    pub fn as_str(self) -> &'static str {
        match self {
            GapKind::Missing => "MISSING",
            GapKind::ChainRestart => "CHAIN_RESTART",
            GapKind::VoidedLink => "VOIDED_LINK",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    /// The line of the record whose back-link breaks.
    pub line: u64,
    pub kind: GapKind,
    /// The record's own hash.
    pub record_sha256: [u8; 32],
    /// What it names (`None` for [`GapKind::ChainRestart`]).
    pub names: Option<[u8; 32]>,
    /// The issued record before it in the file.
    pub after_sha256: [u8; 32],
}

/// What the walk found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainReport {
    /// The newest record that is not voided — the file's chain tip.
    pub tip: Option<[u8; 32]>,
    /// What the first issued record names: the history before the file.
    pub starts_after: Option<[u8; 32]>,
    pub gaps: Vec<Gap>,
}

/// Walk the chain (module docs).
pub fn walk(links: &[Link]) -> Result<ChainReport, Refusal> {
    let mut seen: HashMap<[u8; 32], u64> = HashMap::with_capacity(links.len());
    for link in links {
        if let Some(first) = seen.insert(link.hash, link.line) {
            return Err(Refusal::at(
                "DUPLICATE_IN_FILE",
                link.line,
                format!(
                    "the same document as line {first} (sha256 {})",
                    hex_lower(&link.hash)
                ),
            ));
        }
    }
    let spine: Vec<&Link> = links.iter().filter(|l| !l.voided).collect();
    let in_spine: HashSet<[u8; 32]> = spine.iter().map(|l| l.hash).collect();
    let voided: HashSet<[u8; 32]> = links.iter().filter(|l| l.voided).map(|l| l.hash).collect();
    let mut named: HashMap<[u8; 32], u64> = HashMap::with_capacity(spine.len());
    for link in &spine {
        if let Some(previous) = link.previous {
            if let Some(first) = named.insert(previous, link.line) {
                return Err(Refusal::at(
                    "CHAIN_FORK",
                    link.line,
                    format!(
                        "it names the same previous document as line {first} ({})",
                        hex_lower(&previous)
                    ),
                ));
            }
        }
    }
    let mut report = ChainReport {
        tip: spine.last().map(|l| l.hash),
        starts_after: spine.first().and_then(|l| l.previous),
        gaps: Vec::new(),
    };
    for pair in spine.windows(2) {
        let (before, link) = (pair[0], pair[1]);
        let kind = match link.previous {
            Some(previous) if previous == before.hash => continue,
            Some(previous) if in_spine.contains(&previous) => {
                return Err(Refusal::at(
                    "OUT_OF_ORDER",
                    link.line,
                    format!(
                        "it names {} — a document of this file other than the one before it \
                         (line {}): the file is not in the chain's order",
                        hex_lower(&previous),
                        before.line
                    ),
                ))
            }
            Some(previous) if voided.contains(&previous) => GapKind::VoidedLink,
            Some(_) => GapKind::Missing,
            None => GapKind::ChainRestart,
        };
        report.gaps.push(Gap {
            line: link.line,
            kind,
            record_sha256: link.hash,
            names: link.previous,
            after_sha256: before.hash,
        });
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(line: u64, n: u8, previous: Option<u8>, voided: bool) -> Link {
        Link {
            line,
            hash: [n; 32],
            previous: previous.map(|p| [p; 32]),
            voided,
        }
    }

    #[test]
    fn linked_chain_with_a_voided_record_beside_it() {
        let links = [
            link(2, 1, Some(0), false),
            link(3, 2, Some(1), false),
            link(4, 9, Some(2), true),
            link(5, 3, Some(2), false),
        ];
        let report = walk(&links).unwrap();
        assert_eq!(report.tip, Some([3; 32]));
        assert_eq!(report.starts_after, Some([0; 32]));
        assert!(report.gaps.is_empty());
    }

    #[test]
    fn gaps_are_counted_and_order_breaks_refused() {
        let dropped = [link(2, 1, None, false), link(3, 3, Some(2), false)];
        let report = walk(&dropped).unwrap();
        assert_eq!(report.gaps.len(), 1);
        assert_eq!(report.gaps[0].kind, GapKind::Missing);
        assert_eq!(report.gaps[0].line, 3);

        let swapped = [
            link(2, 1, None, false),
            link(3, 3, Some(2), false),
            link(4, 2, Some(1), false),
        ];
        assert_eq!(walk(&swapped).unwrap_err().code, "OUT_OF_ORDER");

        let fork = [link(2, 1, Some(7), false), link(3, 2, Some(7), false)];
        assert_eq!(walk(&fork).unwrap_err().code, "CHAIN_FORK");

        let twice = [link(2, 1, None, false), link(3, 1, None, true)];
        assert_eq!(walk(&twice).unwrap_err().code, "DUPLICATE_IN_FILE");

        let restart = [link(2, 1, None, false), link(3, 2, None, false)];
        assert_eq!(walk(&restart).unwrap().gaps[0].kind, GapKind::ChainRestart);
    }
}
