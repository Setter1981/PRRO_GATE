//! Archive slice S0 — the exchange format as the gateway reads it: the invented fixture
//! history passes every check of one streamed pass (gzip, format, each record against its own
//! document, the chain), and a file that is not right is refused fail-closed with its stable
//! code. Invented data only (`archive_common`).

mod archive_common;

use std::path::{Path, PathBuf};

use archive_common::*;
use prro::archive::file::FilePass;
use prro::archive::verify::{walk, GapKind, Link, Verified};
use prro::archive::Refusal;
use prro_archive_contract::{Kind, Status, Trailer};
use sha2::{Digest, Sha256};

fn read_all(path: &Path) -> Result<(Vec<Verified>, prro::archive::file::FileFacts), Refusal> {
    let mut pass = FilePass::open(path)?;
    let mut out = Vec::new();
    while let Some(v) = pass.next_record()? {
        out.push(v);
    }
    Ok((out, pass.finish()?))
}

fn code(path: &Path) -> &'static str {
    read_all(path).expect_err("the file must be refused").code
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn links(records: &[Verified]) -> Vec<Link> {
    records
        .iter()
        .map(|v| Link {
            line: v.line,
            hash: v.content_sha256,
            previous: v.facts.previous_hash,
            voided: v.voided(),
        })
        .collect()
}

#[test]
fn the_invented_history_passes_every_check() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = history();
    let path = fixture.write(dir.path(), "history.prro-archive.gz");
    let (records, facts) = read_all(&path).expect("the fixture history is a valid file");

    assert_eq!(records.len(), 19);
    assert_eq!(records.iter().filter(|v| v.voided()).count(), 1);
    let kinds = |k: Kind| records.iter().filter(|v| v.facts.kind == k).count();
    assert_eq!(kinds(Kind::ZReport), 3);
    assert_eq!(kinds(Kind::ShiftOpen), 3);
    assert_eq!(kinds(Kind::OfflineBegin), 1);
    assert_eq!(kinds(Kind::OfflineEnd), 1);
    assert_eq!(kinds(Kind::Return), 2);
    assert_eq!(
        records
            .iter()
            .filter(|v| v.facts.offline_code.is_some())
            .count(),
        4
    );
    // The claims were re-read from the documents themselves.
    let z: Vec<u32> = records.iter().filter_map(|v| v.facts.z_number).collect();
    assert_eq!(z, vec![1, 2, 3]);
    for v in &records {
        assert_eq!(v.facts.register_fn, REGISTER);
        let expected: [u8; 32] = Sha256::digest(xml_of(&v.record)).into();
        assert_eq!(v.content_sha256, expected);
        assert_eq!(v.unchecked_claims, 0, "line {}", v.line);
    }

    // The whole file's hash and size.
    let bytes = std::fs::read(&path).unwrap();
    let file_sha256: [u8; 32] = Sha256::digest(&bytes).into();
    assert_eq!(facts.sha256, file_sha256);
    assert_eq!(facts.bytes, bytes.len() as u64);
    assert_eq!(facts.summary.record_count, 19);

    // One unbroken chain from what precedes the file to its tip; the voided record beside it.
    let report = walk(&links(&records)).unwrap();
    assert!(report.gaps.is_empty(), "{:?}", report.gaps);
    assert_eq!(report.starts_after, Some(BEFORE_THE_FILE));
    assert_eq!(report.tip, Some(hash_of(fixture.records.last().unwrap())));
}

#[test]
fn a_dropped_record_is_a_flagged_gap() {
    let dir = tempfile::tempdir().unwrap();
    let mut records = history().records;
    let dropped = records.remove(7); // day 2's online sale
    let path = Fixture::of(records).write(dir.path(), "gap.gz");
    let (records, _) = read_all(&path).unwrap();
    let report = walk(&links(&records)).unwrap();
    assert_eq!(report.gaps.len(), 1);
    assert_eq!(report.gaps[0].kind, GapKind::Missing);
    assert_eq!(report.gaps[0].names, Some(hash_of(&dropped)));
}

#[test]
fn format_refusals_have_stable_codes() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = history();
    let jsonl = fixture.jsonl();

    // Not gzip at all.
    assert_eq!(code(&write(dir.path(), "plain.jsonl", &jsonl)), "NOT_GZIP");

    // A damaged gzip stream (its CRC).
    let mut gz = gzip(&jsonl);
    let n = gz.len();
    gz[n - 8] ^= 0xff;
    assert_eq!(code(&write(dir.path(), "crc.gz", &gz)), "GZIP_CORRUPT");

    // Cut short: inside the gzip stream, and a complete gzip of JSON Lines without a trailer.
    let gz = gzip(&jsonl);
    assert_eq!(
        code(&write(dir.path(), "cut.gz", &gz[..gz.len() / 2])),
        "TRUNCATED"
    );
    let trailer_at = jsonl[..jsonl.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap()
        + 1;
    assert_eq!(
        code(&write(
            dir.path(),
            "no-trailer.gz",
            &gzip(&jsonl[..trailer_at])
        )),
        "TRUNCATED"
    );

    // A trailer that does not match.
    let bad = raw_jsonl(
        &fixture.header,
        &fixture.records,
        Some(Trailer {
            record_count: fixture.records.len() as u64,
            lines_sha256: "00".repeat(32),
        }),
    );
    assert_eq!(
        code(&write(dir.path(), "trailer.gz", &gzip(&bad))),
        "TRAILER_MISMATCH"
    );

    // A schema version this gateway does not know.
    let mut header = fixture.header.clone();
    header.schema_version = "prro-archive/9".into();
    let future = raw_jsonl(&header, &fixture.records, None);
    assert_eq!(
        code(&write(dir.path(), "future.gz", &gzip(&future))),
        "UNKNOWN_SCHEMA_VERSION"
    );

    // A record line with a field the format does not have.
    let text = String::from_utf8(jsonl.clone()).unwrap();
    let unknown = text.replacen(
        "\"kind\":\"SALE\"",
        "\"kind\":\"SALE\",\"colour\":\"red\"",
        1,
    );
    assert_eq!(
        code(&write(dir.path(), "unknown.gz", &gzip(unknown.as_bytes()))),
        "LINE_UNPARSEABLE"
    );

    // A record that says "not yet delivered".
    let mut records = fixture.records.clone();
    records[9].status = Status::Undelivered;
    let undelivered = raw_jsonl(&header_for(REGISTER, &records), &records, None);
    assert_eq!(
        code(&write(dir.path(), "undelivered.gz", &gzip(&undelivered))),
        "UNDELIVERED_RECORD"
    );
}
