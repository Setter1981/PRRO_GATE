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

/// The file as several gzip members is one file; bytes after the stream are refused.
#[test]
fn gzip_members_and_bytes_after_the_stream() {
    let dir = tempfile::tempdir().unwrap();
    let jsonl = history().jsonl();
    let third = jsonl.len() / 3;
    let mut members = gzip(&jsonl[..third]);
    members.extend(gzip(&jsonl[third..2 * third]));
    members.extend(gzip(&jsonl[2 * third..]));
    let (records, _) = read_all(&write(dir.path(), "members.gz", &members)).unwrap();
    assert_eq!(records.len(), 19);

    let file = history().gz();
    for (name, tail, expected) in [
        ("one-byte.gz", vec![0u8], "TRUNCATED"),
        (
            "garbage.gz",
            b"these bytes are no gzip member".to_vec(),
            "GZIP_CORRUPT",
        ),
        (
            "member.gz",
            gzip(b"{\"record\":{}}\n"),
            "DATA_AFTER_TRAILER",
        ),
    ] {
        let mut bytes = file.clone();
        bytes.extend_from_slice(&tail);
        assert_eq!(code(&write(dir.path(), name, &bytes)), expected, "{name}");
    }
}

/// A file cut anywhere is refused — never read as a shorter valid file.
#[test]
fn a_file_cut_anywhere_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let file = Fixture::of(history().records[..4].to_vec()).gz();
    let path = dir.path().join("cut.gz");
    for cut in (2..file.len()).step_by(3) {
        std::fs::write(&path, &file[..cut]).unwrap();
        let refused = code(&path);
        assert!(
            matches!(refused, "TRUNCATED" | "GZIP_CORRUPT"),
            "cut at {cut}: {refused}"
        );
    }
}

/// Flipped bits anywhere in the compressed file: never a panic, and never a file read
/// differently — each is refused, or (a flip in a field gzip does not check, such as the
/// header's time, or in unused padding bits) read exactly as the original.
#[test]
fn flipped_bits_never_panic_and_never_change_what_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::of(history().records[..2].to_vec());
    let file = fixture.gz();
    let path = dir.path().join("flipped.gz");
    let original: Vec<[u8; 32]> = {
        std::fs::write(&path, &file).unwrap();
        read_all(&path)
            .unwrap()
            .0
            .iter()
            .map(|v| v.content_sha256)
            .collect()
    };
    let (mut refused, mut same) = (0usize, 0usize);
    for pos in 0..file.len() {
        for bit in [0x01u8, 0x10, 0x80] {
            let mut bytes = file.clone();
            bytes[pos] ^= bit;
            std::fs::write(&path, &bytes).unwrap();
            match read_all(&path) {
                Err(_) => refused += 1,
                Ok((records, _)) => {
                    let read: Vec<[u8; 32]> = records.iter().map(|v| v.content_sha256).collect();
                    assert_eq!(read, original, "byte {pos} bit {bit:#04x} changed the file");
                    same += 1;
                }
            }
        }
    }
    println!(
        "TRACE {} flips over {} bytes: refused {refused}, read unchanged {same}",
        refused + same,
        file.len()
    );
    assert!(refused > same, "refused {refused}, read unchanged {same}");
}

/// A tiny file that inflates to gigabytes of one line: refused at the line cap
/// (`LINE_TOO_LONG`) after decompressing no more than the cap.
#[test]
fn a_decompression_bomb_is_refused_at_the_line_cap() {
    let dir = tempfile::tempdir().unwrap();
    let header = prro_archive_contract::encode_line(&prro_archive_contract::Line::Header(
        Box::new(history().header),
    ));
    let mut bomb = gzip(&header);
    let member = gzip(&vec![b'a'; 1 << 20]);
    for _ in 0..4096 {
        bomb.extend_from_slice(&member);
    }
    assert!(bomb.len() < 8 << 20, "{} bytes for 4 GiB", bomb.len());
    let started = std::time::Instant::now();
    assert_eq!(code(&write(dir.path(), "bomb.gz", &bomb)), "LINE_TOO_LONG");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "it stopped at the cap, not after 4 GiB: {:?}",
        started.elapsed()
    );
}

// ─── What is read out of one document ────────────────────────────────────────────────────

/// `read_document` on a thread of its own: a panic or a hang (it promises neither) fails the
/// test with the document named, instead of stopping the run.
fn read_safely(xml: &str) -> Result<prro::archive::content::DocFacts, &'static str> {
    let bytes = xml.as_bytes().to_vec();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(prro::archive::content::read_document(&bytes));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(20)) {
        Ok(read) => read,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("read_document hangs on {xml}")
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            panic!("read_document panics on {xml}")
        }
    }
}

/// The total of a sale whose `<C>` ends in `tail`.
fn total_of(tail: &str) -> Option<i64> {
    let xml = format!(
        r#"<RQ V="1"><DAT DI="7" FN="8000000001" TN="1" V="1" ZN="0"><C T="0"><P N="1" SM="100"></P>{tail}</C><TS>20261102100000</TS></DAT><MAC></MAC></RQ>"#
    );
    read_safely(&xml).expect("a sale").total_kop
}

#[test]
fn a_total_is_read_however_its_attributes_are_written() {
    assert_eq!(total_of(r#"<E N="3" SM="100"></E>"#), Some(100));
    // Either quote.
    assert_eq!(total_of("<E N='3' SM='100'></E>"), Some(100));
    // Blanks around `=`.
    assert_eq!(total_of(r#"<E N = "3" SM = "100"/>"#), Some(100));
    // A longer element whose name starts the same is not the total.
    assert_eq!(
        total_of(r#"<EPZ SM="5"></EPZ><E N="3" SM="100"></E>"#),
        Some(100)
    );
    // A value left open ends with the element.
    assert_eq!(total_of(r#"<E N="3" SM="100>"#), Some(100));
}

#[test]
fn a_total_written_wrong_is_none_never_a_panic_or_a_hang() {
    // No SM, the element closed by a blank and `/`.
    assert_eq!(total_of(r#"<E N="3" />"#), None);
    // A name with no value at the end.
    assert_eq!(total_of(r#"<E N="3" flag>"#), None);
    // `=` with nothing after it.
    assert_eq!(total_of(r#"<E N="3" SM=>"#), None);
}
