//! The password scanner gives the same result however the stream is cut into reads.

mod common;

use common::{frame, spool_view};
use maria304_tap::redact::Redactor;

/// Two streams as a client sends them, and what the spool must hold for each: with CRC
/// (after `CSIN1`) and without.
fn streams() -> Vec<(Vec<u8>, Vec<u8>)> {
    let with_crc: Vec<(Vec<u8>, bool)> = vec![
        (vec![0x00, 0xFD, b'U'], false), // junk, and a false start
        (frame(b"CSIN1", false), false),
        (frame(b"UPAS0123456789\x8A\xA0\xE1\xA8\xE0", true), true),
        (frame(b"CONF", true), true),
        (frame(b"SVSL1QzXw", true), true),
        (frame(b"UPAS9876543210Cashier2", true), true),
        (frame(b"SVSL8", true), true),
    ];
    let without_crc: Vec<(Vec<u8>, bool)> = vec![
        (frame(b"SVSL8Ab3d", false), false),
        (frame(b"DONE", false), false),
        (frame(b"UPAS1112223334Kasa", false), false),
        (frame(b"PREP1", false), false),
    ];
    [with_crc, without_crc]
        .into_iter()
        .map(|parts| {
            let stream: Vec<u8> = parts.iter().flat_map(|(f, _)| f.clone()).collect();
            let expected: Vec<u8> = parts
                .iter()
                .flat_map(|(f, crc)| {
                    // Frames start with 0xFD; the junk part does not.
                    if f.first() == Some(&0xFD) {
                        spool_view(f, *crc)
                    } else {
                        f.clone()
                    }
                })
                .collect();
            (stream, expected)
        })
        .collect()
}

fn redact_in_pieces(stream: &[u8], cuts: &[usize]) -> Vec<u8> {
    let mut redactor = Redactor::new();
    let mut out = Vec::new();
    let mut from = 0;
    for &cut in cuts.iter().chain(std::iter::once(&stream.len())) {
        let mut piece = stream[from..cut].to_vec();
        redactor.redact(&mut piece);
        out.extend(piece);
        from = cut;
    }
    out
}

#[test]
fn the_passwords_are_hidden_whatever_two_cuts_split_the_stream() {
    for (stream, expected) in streams() {
        for first in 0..=stream.len() {
            for second in first..=stream.len() {
                assert_eq!(
                    redact_in_pieces(&stream, &[first, second]),
                    expected,
                    "cut at {first} and {second}"
                );
            }
        }
    }
}

#[test]
fn the_passwords_are_hidden_when_the_stream_comes_one_byte_at_a_time() {
    for (stream, expected) in streams() {
        let every_byte: Vec<usize> = (1..stream.len()).collect();
        assert_eq!(redact_in_pieces(&stream, &every_byte), expected);
    }
}

#[test]
fn no_password_survives_and_every_other_frame_is_untouched() {
    for (stream, expected) in streams() {
        let out = redact_in_pieces(&stream, &[]);
        assert_eq!(out, expected);
        for secret in [
            &b"0123456789"[..],
            b"9876543210",
            b"1QzXw",
            b"QzXw",
            b"8Ab3d",
            b"1112223334",
        ] {
            assert!(
                !out.windows(secret.len()).any(|w| w == secret),
                "{} survived",
                String::from_utf8_lossy(secret)
            );
        }
    }
    // The oracle hides what it should: 10 + 10 password bytes and 5 + 1 SVSL bytes always,
    // plus 2 CRC bytes for each of the four hidden frames with CRC (a CRC byte that already
    // is `*` does not count as changed).
    const PAYLOAD_BYTES: usize = 10 + 10 + 5 + 1;
    const CRC_BYTES: usize = 4 * 2;
    let (stream, expected) = &streams()[0];
    let changed = stream.iter().zip(expected).filter(|(a, b)| a != b).count();
    assert!(changed <= PAYLOAD_BYTES + CRC_BYTES, "{changed}");
    assert!(changed >= PAYLOAD_BYTES, "{changed}");
}
