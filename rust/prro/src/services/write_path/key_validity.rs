//! Signing-key validity at shift open (pilot P0, operator ruling 2026-12-06).
//!
//! A shift may only be opened with a key that outlives it. The rule and its numbers are
//! WebCheck's (`docs/webcheck_reverse_v2/WebCheck/`):
//!
//! - `Signature.cs:665-687` `KeyShiftTimeINN`: the key's end date must be MORE than
//!   `LimitCertificate` minutes ahead of now, default `2160` (`ClassFiscal.cs:56`) — 36 hours,
//!   the longest a shift can last; otherwise `OpenShift` answers error 66 and the shift does
//!   not open (`ClassFiscal.cs:380-394`);
//! - `FormPrint.cs:1289-1297`: less than 15 days left → a warning on every receipt.
//!
//! One deliberate difference. WebCheck ALLOWS the open when it has no end date for the key
//! (`Signature.cs:680-686`). Here every production key carries its date: the session
//! constructors refuse a certificate whose validity cannot be read
//! (`crypto::session`), so a missing date means a session built by a test helper.

use chrono::{DateTime, Duration, Utc};

/// A shift cannot be opened unless the opener's certificate stays valid for MORE than this
/// many minutes. WebCheck's `LimitCertificate` default.
pub const MIN_KEY_VALIDITY_AT_SHIFT_OPEN_MINUTES: i64 = 2160;

/// Below this many days of remaining validity the operator is warned. WebCheck's `< 15`.
pub const KEY_EXPIRY_WARNING_DAYS: i64 = 15;

/// The inbox `operation_type` of a shift open.
const SHIFT_OPEN: &str = "SHIFT_OPEN";

/// Refuse a `SHIFT_OPEN` whose signing key will not outlive the shift.
///
/// `Err(valid_to)` carries the certificate's end date for the log line. Every other
/// operation type passes: a shift that is already open must be able to sell and to close.
///
/// `cert_valid_to == None` passes. Only a session built by `SigningSession::new_for_test`
/// has no date — the production constructors fail the key load instead.
pub fn check_at_shift_open(
    operation_type: &str,
    cert_valid_to: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(), DateTime<Utc>> {
    if operation_type != SHIFT_OPEN {
        return Ok(());
    }
    match cert_valid_to {
        Some(valid_to)
            if valid_to - now <= Duration::minutes(MIN_KEY_VALIDITY_AT_SHIFT_OPEN_MINUTES) =>
        {
            Err(valid_to)
        }
        _ => Ok(()),
    }
}

/// `true` when the key expires in less than [`KEY_EXPIRY_WARNING_DAYS`] days — including a
/// key that has already expired. `false` when the session carries no date.
pub fn expiry_warning(cert_valid_to: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    match cert_valid_to {
        Some(valid_to) => valid_to - now < Duration::days(KEY_EXPIRY_WARNING_DAYS),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    const NOW: &str = "2026-12-06T10:00:00Z";

    #[test]
    fn shift_open_needs_strictly_more_than_36_hours() {
        let now = at(NOW);
        // 36 h + 1 min ahead: opens.
        assert_eq!(
            check_at_shift_open("SHIFT_OPEN", Some(at("2026-12-07T22:01:00Z")), now),
            Ok(())
        );
        // 36 h + 1 s ahead: still more than the margin.
        assert_eq!(
            check_at_shift_open("SHIFT_OPEN", Some(at("2026-12-07T22:00:01Z")), now),
            Ok(())
        );
        // Exactly 36 h ahead: refused (WebCheck compares with a strict `>`).
        let edge = at("2026-12-07T22:00:00Z");
        assert_eq!(
            check_at_shift_open("SHIFT_OPEN", Some(edge), now),
            Err(edge)
        );
        // One second short of the margin.
        let short = at("2026-12-07T21:59:59Z");
        assert_eq!(
            check_at_shift_open("SHIFT_OPEN", Some(short), now),
            Err(short)
        );
        // Already expired.
        let past = at("2026-12-05T10:00:00Z");
        assert_eq!(
            check_at_shift_open("SHIFT_OPEN", Some(past), now),
            Err(past)
        );
    }

    #[test]
    fn only_shift_open_is_gated() {
        let now = at(NOW);
        let expired = Some(at("2020-01-01T00:00:00Z"));
        for op in [
            "SELL",
            "RETURN",
            "Z_REPORT",
            "SHIFT_CLOSE",
            "SERVICE_IN",
            "SERVICE_OUT",
            "X_REPORT",
            "shift_open",
            "",
        ] {
            assert_eq!(check_at_shift_open(op, expired, now), Ok(()), "{op:?}");
        }
    }

    #[test]
    fn a_session_without_a_date_is_not_gated() {
        assert_eq!(check_at_shift_open("SHIFT_OPEN", None, at(NOW)), Ok(()));
        assert!(!expiry_warning(None, at(NOW)));
    }

    #[test]
    fn warning_starts_below_15_days() {
        let now = at(NOW);
        // Exactly 15 days left: no warning yet.
        assert!(!expiry_warning(Some(at("2026-12-21T10:00:00Z")), now));
        // One second less than 15 days: warning.
        assert!(expiry_warning(Some(at("2026-12-21T09:59:59Z")), now));
        // 14 days left.
        assert!(expiry_warning(Some(at("2026-12-20T10:00:00Z")), now));
        // Already expired.
        assert!(expiry_warning(Some(at("2026-12-01T10:00:00Z")), now));
        // Far ahead.
        assert!(!expiry_warning(Some(at("2027-12-06T10:00:00Z")), now));
    }

    #[test]
    fn the_numbers_are_webchecks() {
        assert_eq!(MIN_KEY_VALIDITY_AT_SHIFT_OPEN_MINUTES, 36 * 60);
        assert_eq!(KEY_EXPIRY_WARNING_DAYS, 15);
    }
}
