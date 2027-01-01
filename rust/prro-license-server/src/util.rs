//! Small helpers: times, tax and dealer numbers, random tokens, constant-time comparison.

use chrono::{DateTime, SecondsFormat, SubsecRound, Utc};
use subtle::ConstantTimeEq;

/// RFC 3339, UTC, whole seconds — the form every time column holds (sortable as text).
pub fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Down to the whole second.
pub fn whole_second(t: DateTime<Utc>) -> DateTime<Utc> {
    t.trunc_subsecs(0)
}

/// A client's tax number: 1 to 20 letters, digits and `-` (a person without a tax number has the
/// passport's letters there).
pub fn tax_number_ok(t: &str) -> bool {
    (1..=20).contains(&t.chars().count()) && t.chars().all(|c| c.is_alphanumeric() || c == '-')
}

/// A dealer's EDRPOU (8 digits), or a sole proprietor's tax number in its place (10).
pub fn edrpou_ok(t: &str) -> bool {
    matches!(t.len(), 8 | 10) && t.bytes().all(|b| b.is_ascii_digit())
}

/// The gateway's install id.
pub fn install_id_ok(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A person's or a gateway's text: trimmed, without control characters, at most `max`
/// characters.
pub fn clean(s: &str, max: usize) -> String {
    let t: String = s
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect();
    t.trim_end().to_string()
}

/// Equal in time independent of where the first difference is (lengths may leak).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// `n` random bytes from the OS, as hex.
pub fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).expect("the OS random source");
    hex::encode(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_ids() {
        assert!(tax_number_ok("12345678") && tax_number_ok("АА123456"));
        assert!(!tax_number_ok("") && !tax_number_ok("1 2") && !tax_number_ok(&"1".repeat(21)));
        assert!(edrpou_ok("12345678") && edrpou_ok("1234567890"));
        assert!(!edrpou_ok("123456789") && !edrpou_ok("1234567x") && !edrpou_ok(""));
        assert!(install_id_ok("0123abcdef") && !install_id_ok("../x") && !install_id_ok(""));
        assert_eq!(clean("  a\u{7}b\nc  ", 2), "ab");
        assert!(ct_eq(b"abc", b"abc") && !ct_eq(b"abc", b"abd") && !ct_eq(b"ab", b"abc"));
    }
}
