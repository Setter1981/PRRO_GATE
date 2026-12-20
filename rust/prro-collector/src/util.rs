//! Small helpers: times, hashes, random tokens, constant-time comparison.

use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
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

/// `YYYY-MM-DD` of `t` in the shops' zone — the day every daily figure belongs to.
pub fn local_day(t: DateTime<Utc>, tz: Tz) -> String {
    t.with_timezone(&tz).format("%Y-%m-%d").to_string()
}

/// The shops' day a client time belongs to (as [`client_day`], in `tz`): the server's day when
/// the client time does not parse or lies more than a day in the server's future.
pub fn client_local_day(client: &str, now: DateTime<Utc>, tz: Tz) -> String {
    match parse_ts(client) {
        Some(t) if t <= now + chrono::Duration::days(1) => local_day(t, tz),
        _ => local_day(now, tz),
    }
}

/// The local day `day` (`YYYY-MM-DD` in `tz`) as UTC instants: its first moment and the next
/// day's. (A zone's clock change never falls at midnight in the shops' zone; should one, the
/// earlier of the two midnights is taken.)
pub fn day_bounds(day: &str, tz: Tz) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let d = parse_day(day)?;
    let at = |d: NaiveDate| {
        tz.from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
            .earliest()
            .map(|t| t.with_timezone(&Utc))
    };
    Some((at(d)?, at(d.succ_opt()?)?))
}

/// The local day before `day` (`YYYY-MM-DD`).
pub fn day_before(day: &str) -> Option<String> {
    parse_day(day)?
        .pred_opt()
        .map(|d| d.format("%Y-%m-%d").to_string())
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

    /// Kyiv: 23:30 and 00:30 local, in winter (UTC+2) and in summer (UTC+3) — the shops' day,
    /// not the UTC one (00:30 local is still the previous day in UTC).
    #[test]
    fn the_shops_day_is_the_local_one_in_winter_and_in_summer() {
        let kyiv = chrono_tz::Europe::Kyiv;
        let now = parse_ts("2026-12-31T00:00:00Z").unwrap();
        for (at, want) in [
            ("2026-12-14T21:30:00Z", "2026-12-14"), // 23:30 winter
            ("2026-12-14T22:30:00Z", "2026-12-15"), // 00:30 winter
            ("2026-07-14T20:30:00Z", "2026-07-14"), // 23:30 summer
            ("2026-07-14T21:30:00Z", "2026-07-15"), // 00:30 summer
        ] {
            assert_eq!(local_day(parse_ts(at).unwrap(), kyiv), want, "{at}");
            assert_eq!(client_local_day(at, now, kyiv), want, "{at}");
        }
        assert_eq!(
            client_local_day("garbage", parse_ts("2026-12-14T22:30:00Z").unwrap(), kyiv),
            "2026-12-15"
        );
        let (from, to) = day_bounds("2026-12-15", kyiv).unwrap();
        assert_eq!(
            (ts(from), ts(to)),
            ("2026-12-14T22:00:00Z".into(), "2026-12-15T22:00:00Z".into())
        );
        // The day of the spring clock change is 23 hours long.
        let (from, to) = day_bounds("2026-03-29", kyiv).unwrap();
        assert_eq!(
            (ts(from), ts(to)),
            ("2026-03-28T22:00:00Z".into(), "2026-03-29T21:00:00Z".into())
        );
        assert_eq!(day_before("2026-01-01").as_deref(), Some("2025-12-31"));
    }
}
