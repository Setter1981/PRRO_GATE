//! Small helpers: times, hashes, random tokens, constant-time comparison.

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// RFC 3339, UTC, whole seconds — the form every time column holds (sortable as text).
pub fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A stored or client time back to a value (`None` when it does not parse).
pub fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// `YYYY-MM-DD` (UTC).
pub fn day(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d").to_string()
}

pub fn parse_day(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// The UTC day a client time belongs to — or the server's day when the client time does not
/// parse or lies more than a day in the server's future (a wrong PC clock).
pub fn client_day(client: &str, now: DateTime<Utc>) -> String {
    match parse_ts(client) {
        Some(t) if t <= now + chrono::Duration::days(1) => day(t),
        _ => day(now),
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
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

/// Cut `s` to at most `max` bytes on a character boundary.
pub fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_round_trip_and_client_days_fall_back() {
        let t = parse_ts("2026-12-11T10:00:00Z").unwrap();
        assert_eq!(ts(t), "2026-12-11T10:00:00Z");
        assert_eq!(client_day("2026-12-10T23:00:00Z", t), "2026-12-10");
        assert_eq!(client_day("garbage", t), "2026-12-11");
        assert_eq!(client_day("2027-01-30T00:00:00Z", t), "2026-12-11");
        assert!(ct_eq(b"abc", b"abc") && !ct_eq(b"abc", b"abd") && !ct_eq(b"ab", b"abc"));
        assert_eq!(truncate("абв", 3), "а");
    }
}
