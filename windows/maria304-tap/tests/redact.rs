//! The password scanner gives the same result however the stream is cut into reads.

mod common;

use common::frame;
use maria304_tap::redact::Redactor;

/// A stream with two logins among other frames, and what the spool must hold for it.
fn stream_and_expected() -> (Vec<u8>, Vec<u8>) {
    let mut stream = vec![0x00, 0xFD, b'U']; // junk, and a false start
    stream.extend(frame(b"CSIN1", false));
    stream.extend(frame(b"UPAS0123456789\x8A\xA0\xE1\xA8\xE0", true));
    stream.extend(frame(b"CONF", true));
    stream.extend(frame(b"UPAS9876543210Cashier2", true));
    let mut expected = stream.clone();
    let mut from = 0;
    while let Some(at) = expected[from..]
        .windows(5)
        .position(|w| w == b"\xFDUPAS")
        .map(|p| p + from + 5)
    {
        expected[at..at + 10].copy_from_slice(b"**********");
        from = at + 10;
    }
    assert_eq!(
        expected.iter().filter(|&&b| b == b'*').count(),
        20,
        "two passwords to hide"
    );
    (stream, expected)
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
fn the_password_is_hidden_whatever_two_cuts_split_the_stream() {
    let (stream, expected) = stream_and_expected();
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

#[test]
fn the_password_is_hidden_when_the_stream_comes_one_byte_at_a_time() {
    let (stream, expected) = stream_and_expected();
    let every_byte: Vec<usize> = (1..stream.len()).collect();
    assert_eq!(redact_in_pieces(&stream, &every_byte), expected);
}

#[test]
fn only_the_password_changes() {
    let (stream, expected) = stream_and_expected();
    let changed: Vec<usize> = (0..stream.len())
        .filter(|&i| stream[i] != expected[i])
        .collect();
    assert_eq!(changed.len(), 20);
    assert!(changed.iter().all(|&i| stream[i].is_ascii_digit()));
}
