//! The signature file of several lines — the kit's signature file and the gateway's second
//! signature file (`manifest.json.sig2`), one format, frozen with its first reader (design
//! `2026-12-19-component-updates.md` §3.2, §15).
//!
//! ```text
//! ed25519 <128 hex digits>
//! ed25519 <128 hex digits>
//! ```
//!
//! The rules, exactly:
//!
//! * One or more lines, each `<algorithm> <hex>`: a detached signature over the manifest's
//!   exact bytes. The algorithm is a token of `a-z`, `0-9` and `-`; the hex is of even length
//!   (either case). Words are separated by ASCII white space (spaces, tabs; a `\r` before the
//!   `\n` is white space too), and white space before the first or after the second word is
//!   allowed.
//! * At most [`MAX_SIGNATURE_FILE_LINES`] lines and [`MAX_SIGNATURE_FILE_BYTES`] bytes.
//! * Lines end with `\n`. **A final `\n` ends the last line; it does not begin another**, so
//!   `ed25519 <hex>\n` (what the release tool writes, and today's one-line `manifest.json.sig`)
//!   is one line, and so is the same without the final `\n`. **Any other empty line** — one in
//!   the middle, a second `\n` at the end, a line of white space only — **is a line that is
//!   not two words, and refuses the file.** An empty file is refused.
//! * Today's one algorithm is `ed25519`, 128 hex digits. **A line of an algorithm this reader
//!   does not know is ignored and counts toward nothing** (a later algorithm rides beside the
//!   old one with no flag day) — but it must still follow the grammar above: a line whose
//!   algorithm is not a token, or whose hex is not hex of even length, refuses the file
//!   whatever its algorithm. A line of a known algorithm that is malformed, a line that is
//!   not two words, or more than 16 lines, refuses the file.
//!
//! Which keys must have made the lines is not this module's question: the trust root answers
//! it ([`crate::TrustRoot`]). U1's own one-line signature file (`manifest.json.sig`) keeps its
//! own frozen parser, [`crate::parse_signature`]; nothing here changes it.

use crate::release::from_hex;

/// Largest signature file: 64 KiB (room for an algorithm with long signatures).
pub const MAX_SIGNATURE_FILE_BYTES: usize = 64 * 1024;

/// Most lines in a signature file.
pub const MAX_SIGNATURE_FILE_LINES: usize = 16;

/// The one algorithm this reader knows.
pub const ED25519: &str = "ed25519";

/// A signature line of an algorithm this reader knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureLine {
    /// `ed25519 <128 hex>`: a detached Ed25519 signature.
    Ed25519([u8; 64]),
}

impl SignatureLine {
    /// Does this line verify `bytes` with `public_key`?
    pub(crate) fn verifies(&self, public_key: &[u8; 32], bytes: &[u8]) -> bool {
        match self {
            SignatureLine::Ed25519(signature) => {
                ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
                    .verify(bytes, signature)
                    .is_ok()
            }
        }
    }
}

/// A signature file that follows the rules (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureFile {
    /// The lines of an algorithm this reader knows, in the file's order.
    pub lines: Vec<SignatureLine>,
    /// How many lines of an algorithm this reader does not know were ignored.
    pub ignored: usize,
}

/// Why a signature file is refused (module docs). Lines are counted from 1.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignatureFileRefusal {
    #[error("the signature file is empty")]
    Empty,
    #[error(
        "the signature file has {0} bytes; a signature file has at most \
         {MAX_SIGNATURE_FILE_BYTES}"
    )]
    TooLarge(usize),
    #[error(
        "the signature file has {0} lines; a signature file has at most \
         {MAX_SIGNATURE_FILE_LINES}"
    )]
    TooManyLines(usize),
    #[error("line {0} of the signature file is not two words, `<algorithm> <hex>`")]
    NotTwoWords(usize),
    #[error("line {0} of the signature file: the algorithm is not a token of a-z, 0-9 and `-`")]
    BadAlgorithm(usize),
    #[error("line {0} of the signature file: the signature is not hex of even length")]
    BadHex(usize),
    #[error("line {0} of the signature file: an `ed25519` signature is 128 hex digits")]
    MalformedEd25519(usize),
}

/// Is `word` an algorithm token: one or more of `a-z`, `0-9`, `-`?
fn is_algorithm_token(word: &[u8]) -> bool {
    !word.is_empty()
        && word
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Parse a signature file (module docs: the rules, exactly).
pub fn parse_signature_file(bytes: &[u8]) -> Result<SignatureFile, SignatureFileRefusal> {
    if bytes.is_empty() {
        return Err(SignatureFileRefusal::Empty);
    }
    if bytes.len() > MAX_SIGNATURE_FILE_BYTES {
        return Err(SignatureFileRefusal::TooLarge(bytes.len()));
    }
    // A final `\n` ends the last line; it does not begin another.
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let lines: Vec<&[u8]> = body.split(|&b| b == b'\n').collect();
    if lines.len() > MAX_SIGNATURE_FILE_LINES {
        return Err(SignatureFileRefusal::TooManyLines(lines.len()));
    }
    let mut file = SignatureFile {
        lines: Vec::new(),
        ignored: 0,
    };
    for (index, line) in lines.into_iter().enumerate() {
        let number = index + 1;
        let words: Vec<&[u8]> = line
            .split(u8::is_ascii_whitespace)
            .filter(|word| !word.is_empty())
            .collect();
        let [algorithm, hex] = words.as_slice() else {
            return Err(SignatureFileRefusal::NotTwoWords(number));
        };
        if !is_algorithm_token(algorithm) {
            return Err(SignatureFileRefusal::BadAlgorithm(number));
        }
        if hex.len() % 2 != 0 || !hex.iter().all(u8::is_ascii_hexdigit) {
            return Err(SignatureFileRefusal::BadHex(number));
        }
        if *algorithm == ED25519.as_bytes() {
            // Every byte is an ASCII hex digit (checked above), so this is text.
            let signature = std::str::from_utf8(hex)
                .ok()
                .and_then(from_hex::<64>)
                .ok_or(SignatureFileRefusal::MalformedEd25519(number))?;
            file.lines.push(SignatureLine::Ed25519(signature));
        } else {
            file.ignored += 1;
        }
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::{generate_key_pair, sign_manifest};

    const MANIFEST: &[u8] = b"{\"schema_version\":1}";

    /// A signature line (as the release tool writes it, with its `\n`) by a fresh key.
    fn line() -> String {
        let (pkcs8, _) = generate_key_pair().unwrap();
        sign_manifest(&pkcs8, MANIFEST).unwrap()
    }

    fn ed25519_of(line: &str) -> SignatureLine {
        let hex = line.trim().strip_prefix("ed25519 ").unwrap();
        SignatureLine::Ed25519(from_hex::<64>(hex).unwrap())
    }

    fn parse(text: &str) -> Result<SignatureFile, SignatureFileRefusal> {
        parse_signature_file(text.as_bytes())
    }

    /// Today's one-line `manifest.json.sig` — `ed25519 <128 hex>\n` — is a signature file of
    /// one line, and so is the same without its final newline.
    #[test]
    fn todays_one_line_file_is_a_signature_file_of_one_line() {
        let l = line();
        assert!(l.ends_with('\n'));
        for text in [l.clone(), l.trim_end().to_string()] {
            assert_eq!(
                parse(&text),
                Ok(SignatureFile {
                    lines: vec![ed25519_of(&l)],
                    ignored: 0
                }),
                "{text:?}"
            );
        }
    }

    /// Several lines, each ended by `\n` (what the release tool appends), are read in order.
    #[test]
    fn several_lines_are_read_in_order() {
        let (a, b, c) = (line(), line(), line());
        let file = parse(&format!("{a}{b}{c}")).unwrap();
        assert_eq!(
            file.lines,
            vec![ed25519_of(&a), ed25519_of(&b), ed25519_of(&c)]
        );
        assert_eq!(file.ignored, 0);
    }

    /// White space around and between the two words is white space — spaces, tabs, a `\r`
    /// before the `\n` (a file that passed through Windows) — and hex in capitals is hex.
    #[test]
    fn white_space_around_the_words_and_capital_hex_are_allowed() {
        let l = line();
        let hex = l.trim().strip_prefix("ed25519 ").unwrap();
        for text in [
            format!("ed25519  {hex}\n"),
            format!("  ed25519\t{hex}  \n"),
            format!("ed25519 {hex}\r\n{l}"),
            format!("ed25519 {}\n", hex.to_uppercase()),
        ] {
            let file = parse(&text).unwrap_or_else(|e| panic!("{text:?}: {e}"));
            assert_eq!(file.lines[0], ed25519_of(&l), "{text:?}");
        }
    }

    /// The empty-line rule: a final `\n` ends the last line, every other empty line (in the
    /// middle, a second `\n` at the end, white space only, a file of one `\n`) is a line that
    /// is not two words and refuses the file; an empty file is refused.
    #[test]
    fn an_empty_line_other_than_the_final_newline_refuses_the_file() {
        let (a, b) = (line(), line());
        assert_eq!(parse(""), Err(SignatureFileRefusal::Empty));
        for (text, at) in [
            (format!("{a}\n{b}"), 2),
            (format!("{a}{b}\n"), 3),
            (format!("{a}   \n{b}"), 2),
            ("\n".to_string(), 1),
            ("\n\n".to_string(), 1),
            (format!("\n{a}"), 1),
        ] {
            assert_eq!(
                parse(&text),
                Err(SignatureFileRefusal::NotTwoWords(at)),
                "{text:?}"
            );
        }
    }

    /// A line that is not two words refuses the file: one word, three words.
    #[test]
    fn a_line_that_is_not_two_words_refuses_the_file() {
        let a = line();
        let hex = a.trim().strip_prefix("ed25519 ").unwrap();
        for (text, at) in [
            (format!("{a}ed25519\n"), 2),
            (format!("ed25519 {hex} {hex}\n"), 1),
            (format!("{a}future-alg 00 00\n"), 2),
            (format!("{hex}\n"), 1),
        ] {
            assert_eq!(
                parse(&text),
                Err(SignatureFileRefusal::NotTwoWords(at)),
                "{text:?}"
            );
        }
    }

    /// A line of an algorithm this reader does not know is IGNORED — counted as ignored,
    /// contributing no line — when it follows the grammar; the known lines beside it are read.
    #[test]
    fn a_line_of_an_unknown_algorithm_is_ignored() {
        let a = line();
        let file = parse(&format!("future-alg-2 00ff\n{a}pq9 {}\n", "ab".repeat(700))).unwrap();
        assert_eq!(file.lines, vec![ed25519_of(&a)]);
        assert_eq!(file.ignored, 2);
        // Only unknown lines: a file with nothing this reader can count — not an error here
        // (the trust root counts nothing from it).
        let file = parse("x 00\n").unwrap();
        assert_eq!((file.lines.len(), file.ignored), (0, 1));
    }

    /// The algorithm is a token of a-z, 0-9 and `-`: digits and `-` are in it; capitals, `_`,
    /// `.` and anything else are not — and such a line refuses, whatever it says.
    #[test]
    fn the_algorithm_is_a_token_of_lower_case_letters_digits_and_dashes() {
        for good in ["a", "x-1", "0", "-", "ed448-v2"] {
            assert!(is_algorithm_token(good.as_bytes()), "{good}");
            assert_eq!(
                parse(&format!("{good} 00")).map(|f| f.ignored),
                Ok(1),
                "{good}"
            );
        }
        for bad in [
            "ED25519", "Ed25519", "ed_25519", "ed.25519", "é", "ed25519:",
        ] {
            assert!(!is_algorithm_token(bad.as_bytes()), "{bad}");
            assert_eq!(
                parse(&format!("{bad} 00")),
                Err(SignatureFileRefusal::BadAlgorithm(1)),
                "{bad}"
            );
        }
        assert!(!is_algorithm_token(b""));
    }

    /// The hex of ANY line is hex of even length: an odd length or a non-hex digit refuses the
    /// file — for an unknown algorithm too.
    #[test]
    fn the_hex_of_any_line_is_hex_of_even_length() {
        let a = line();
        for (text, at) in [
            ("future 0\n".to_string(), 1),
            (format!("{a}future 000\n"), 2),
            ("future 0g\n".to_string(), 1),
            ("future zz\n".to_string(), 1),
            (format!("ed25519 {}\n", "0".repeat(127)), 1),
        ] {
            assert_eq!(
                parse(&text),
                Err(SignatureFileRefusal::BadHex(at)),
                "{text:?}"
            );
        }
        assert_eq!(parse("future 0000").map(|f| f.ignored), Ok(1));
    }

    /// A line of the KNOWN algorithm that is malformed — hex of even length but not 128
    /// digits — refuses the file (it is never ignored as if unknown).
    #[test]
    fn a_malformed_line_of_a_known_algorithm_refuses_the_file() {
        let a = line();
        for (text, at) in [
            (format!("ed25519 {}\n", "0".repeat(126)), 1),
            (format!("ed25519 {}\n", "0".repeat(130)), 1),
            (format!("{a}ed25519 00\n"), 2),
        ] {
            assert_eq!(
                parse(&text),
                Err(SignatureFileRefusal::MalformedEd25519(at)),
                "{text:?}"
            );
        }
        assert_eq!(
            parse(&format!("ed25519 {}\n", "0".repeat(128))).map(|f| f.lines.len()),
            Ok(1)
        );
    }

    /// At most 16 lines: 16 are read, 17 refuse the file — whatever the lines are.
    #[test]
    fn sixteen_lines_are_read_seventeen_refuse_the_file() {
        let a = line();
        let sixteen = a.repeat(16);
        assert_eq!(parse(&sixteen).map(|f| f.lines.len()), Ok(16));
        assert_eq!(
            parse(&format!("{sixteen}{a}")),
            Err(SignatureFileRefusal::TooManyLines(17))
        );
        assert_eq!(
            parse(&a.repeat(40)),
            Err(SignatureFileRefusal::TooManyLines(40))
        );
        // Unknown lines count too, and the count comes before any line is read.
        assert_eq!(
            parse(&format!("{}x 00", "x 00\n".repeat(16))),
            Err(SignatureFileRefusal::TooManyLines(17))
        );
        assert_eq!(
            parse(&format!("{}not two words at all\n", "x 00\n".repeat(16))),
            Err(SignatureFileRefusal::TooManyLines(17))
        );
    }

    /// At most 64 KiB: a file of exactly 65 536 bytes is read, one byte more refuses it.
    #[test]
    fn a_file_of_exactly_64_kib_is_read_one_byte_more_refuses_it() {
        // "xy <hex>\n": 3 + hex + 1 bytes, the hex of even length; one letter more is one
        // byte more and nothing else.
        let at_cap = format!("xy {}\n", "0".repeat(MAX_SIGNATURE_FILE_BYTES - 4));
        assert_eq!(at_cap.len(), MAX_SIGNATURE_FILE_BYTES);
        assert_eq!(parse(&at_cap).map(|f| f.ignored), Ok(1));
        let over = format!("xyz {}\n", "0".repeat(MAX_SIGNATURE_FILE_BYTES - 4));
        assert_eq!(over.len(), MAX_SIGNATURE_FILE_BYTES + 1);
        assert_eq!(
            parse(&over),
            Err(SignatureFileRefusal::TooLarge(MAX_SIGNATURE_FILE_BYTES + 1))
        );
        let far_over = format!("x {}\n", "00".repeat(MAX_SIGNATURE_FILE_BYTES));
        assert_eq!(
            parse(&far_over),
            Err(SignatureFileRefusal::TooLarge(far_over.len()))
        );
    }

    /// Bytes that are not text are not a signature file.
    #[test]
    fn bytes_that_are_not_text_refuse_the_file() {
        assert_eq!(
            parse_signature_file(b"ed25519 \xff\xfe\n"),
            Err(SignatureFileRefusal::BadHex(1))
        );
        assert_eq!(
            parse_signature_file(b"\xffd25519 00\n"),
            Err(SignatureFileRefusal::BadAlgorithm(1))
        );
    }

    /// A known line verifies exactly what its key signed.
    #[test]
    fn a_line_verifies_what_its_key_signed_and_nothing_else() {
        let (pkcs8, public) = generate_key_pair().unwrap();
        let (_, other) = generate_key_pair().unwrap();
        let l = ed25519_of(&sign_manifest(&pkcs8, MANIFEST).unwrap());
        assert!(l.verifies(&public, MANIFEST));
        assert!(!l.verifies(&other, MANIFEST));
        assert!(!l.verifies(&public, b"{\"schema_version\":2}"));
    }
}
