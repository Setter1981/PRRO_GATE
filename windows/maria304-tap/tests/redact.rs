//! The password scanner gives the same result however the stream is cut into reads, and never
//! lets a password through whatever the CRC state of the connection turns out to be.

mod common;

use common::{frame, spool_view};
use maria304_tap::redact::Redactor;

/// A login whose CRC starts with `0xFD` — the byte that also starts a frame.
fn login_whose_crc_starts_with_0xfd() -> Vec<u8> {
    (0u32..)
        .map(|i| frame(format!("UPAS7391046285Cashier{i}").as_bytes(), true))
        .find(|f| f[f.len() - 2] == 0xFD)
        .expect("one in 256 does")
}

/// Streams as a client might send them (frames or junk, in order).
fn streams() -> Vec<Vec<Vec<u8>>> {
    vec![
        // The normal case: CSIN1, then frames with a CRC.
        vec![
            vec![0x00, 0xFD, b'U'], // junk, and a false start
            frame(b"CSIN1", true),
            frame(b"UPAS0123456789\x8A\xA0\xE1\xA8\xE0", true),
            frame(b"CONF", true),
            frame(b"SVSL1QzXw", true),
            frame(b"UPAS9876543210Cashier2", true),
            frame(b"SVSL8", true),
        ],
        // No CRC at all.
        vec![
            frame(b"SVSL8Ab3d", false),
            frame(b"DONE", false),
            frame(b"UPAS1112223334Kasa", false),
            frame(b"PREP1", false),
        ],
        // CRC on, but nothing said so: a login whose CRC starts with 0xFD.
        vec![login_whose_crc_starts_with_0xfd(), frame(b"CONF", true)],
        // CSIN1 said, yet the frames carry no CRC, and the login is retried at once.
        vec![
            frame(b"CSIN1", false),
            frame(b"UPAS5550001119A", false),
            frame(b"UPAS5550001119A", false),
            frame(b"SVSL2Zz9", false),
            frame(b"UPAS4440002228B", false),
        ],
    ]
}

const SECRETS: [&[u8]; 9] = [
    b"0123456789",
    b"9876543210",
    b"QzXw",
    b"Ab3d",
    b"1112223334",
    b"7391046285",
    b"5550001119",
    b"Zz9",
    b"4440002228",
];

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

fn assert_no_secret(out: &[u8]) {
    for secret in SECRETS {
        assert!(
            !out.windows(secret.len()).any(|w| w == secret),
            "{} survived in {}",
            String::from_utf8_lossy(secret),
            String::from_utf8_lossy(out)
        );
    }
}

#[test]
fn the_passwords_are_hidden_whatever_two_cuts_split_the_stream() {
    for parts in streams() {
        let stream = parts.concat();
        let expected = spool_view(&parts);
        assert_no_secret(&expected);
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
    for parts in streams() {
        let stream = parts.concat();
        let every_byte: Vec<usize> = (1..stream.len()).collect();
        let out = redact_in_pieces(&stream, &every_byte);
        assert_no_secret(&out);
        assert_eq!(out, spool_view(&parts));
    }
}

#[test]
fn a_crc_that_starts_with_0xfd_is_hidden_although_crc_was_never_announced() {
    let login = login_whose_crc_starts_with_0xfd();
    let mut stream = login.clone();
    stream.extend(frame(b"CONF", true));
    let out = redact_in_pieces(&stream, &[]);
    let end = login.len() - 3;
    assert_eq!(out[end], 0xFE);
    assert_eq!(
        &out[end + 1..end + 3],
        b"**",
        "the login's CRC was written in clear"
    );
    assert_eq!(&out[login.len()..], &frame(b"CONF", true)[..]);
}

#[test]
fn a_login_retried_right_after_a_login_without_crc_is_hidden_although_csin1_was_said() {
    let parts = [
        frame(b"CSIN1", false),
        frame(b"UPAS5550001119A", false),
        frame(b"UPAS4440002228B", false),
    ];
    let out = redact_in_pieces(&parts.concat(), &[]);
    assert_no_secret(&out);
    assert_eq!(out, spool_view(&parts));
}

#[test]
fn only_what_is_hidden_changes() {
    // The normal stream: 10 + 10 password bytes, 5 + 1 SVSL bytes, and two bytes after each of
    // the four hidden frames (a byte that already was `*` does not count as changed).
    const PAYLOAD_BYTES: usize = 10 + 10 + 5 + 1;
    const AFTER_BYTES: usize = 4 * 2;
    let parts = &streams()[0];
    let stream = parts.concat();
    let out = redact_in_pieces(&stream, &[]);
    let changed = stream.iter().zip(&out).filter(|(a, b)| a != b).count();
    assert!(changed <= PAYLOAD_BYTES + AFTER_BYTES, "{changed}");
    assert!(changed >= PAYLOAD_BYTES, "{changed}");
}
