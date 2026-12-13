//! The check link the QR code carries (ФКЧ-1 row 29, ФКЧ-2 row 25, ФКЧ-4 row 14).
//!
//! Form (the law's template and the incumbent's parameter order):
//! `https://cabinet.tax.gov.ua/cashregs/check?id=<n>&date=<YYYYMMDD>&time=<HHMM>&fn=<fn>&sm=<sum>`
//! plus `&mac=<hash>` for a document issued offline (the law: «зазначається лише для чеків,
//! створених … в режимі офлайн»).
//!
//! Which form the cabinet accepts was not tested (spec risk R1): the law's template says
//! `time=HHmm`, its legend `HHmmss`, the protocol text shows `10:51:40`; the incumbent also puts
//! `mac` on online receipts. One constant and one flag below switch those two choices without
//! touching anything else.

use crate::model::{DocNumber, LocalDateTime};
use crate::text::money;

/// The tax service's receipt-check page.
pub const CABINET_CHECK_URL: &str = "https://cabinet.tax.gov.ua/cashregs/check";

/// R1 constant: `false` → `time=HHMM` (the law's template, the incumbent); `true` → `HHMMSS`
/// (the law's legend).
pub const LINK_TIME_WITH_SECONDS: bool = false;

/// R1 flag: `false` → `mac` only on a document issued offline (the law); `true` → also on an
/// online one when its hash is known (the incumbent).
pub const LINK_MAC_ON_ONLINE: bool = false;

/// The check link of one document.
///
/// `number` is the printed fiscal number (online: the tax service's; offline: the offline
/// number). `total_kop` is the operation's sum (`sm`, two decimals, dot). `doc_hash_hex` is the
/// document's own hash (lower-case hex); it becomes `mac` for an offline document (and for an
/// online one only under [`LINK_MAC_ON_ONLINE`]).
pub fn check_link(
    fiscal_number: &str,
    number: &DocNumber,
    issued_at: &LocalDateTime,
    total_kop: i64,
    doc_hash_hex: Option<&str>,
) -> String {
    build(
        fiscal_number,
        number,
        issued_at,
        total_kop,
        doc_hash_hex,
        LINK_TIME_WITH_SECONDS,
        LINK_MAC_ON_ONLINE,
    )
}

fn build(
    fiscal_number: &str,
    number: &DocNumber,
    at: &LocalDateTime,
    total_kop: i64,
    doc_hash_hex: Option<&str>,
    time_with_seconds: bool,
    mac_on_online: bool,
) -> String {
    let time = if time_with_seconds {
        format!("{:02}{:02}{:02}", at.hour, at.minute, at.second)
    } else {
        format!("{:02}{:02}", at.hour, at.minute)
    };
    let mut link = format!(
        "{CABINET_CHECK_URL}?id={}&date={:04}{:02}{:02}&time={time}&fn={}&sm={}",
        encode(number.as_str()),
        at.year,
        at.month,
        at.day,
        encode(fiscal_number),
        money(total_kop),
    );
    if let Some(hash) = doc_hash_hex {
        if number.is_offline() || mac_on_online {
            link.push_str("&mac=");
            link.push_str(&encode(hash));
        }
    }
    link
}

/// Percent-encode everything outside the URL-unreserved set (letters, digits, `-._~`).
/// Fiscal numbers and hashes never need it; this only keeps a garbled value from breaking the
/// query.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

    fn at(hour: u8, minute: u8, second: u8) -> LocalDateTime {
        LocalDateTime {
            year: 2026,
            month: 12,
            day: 5,
            hour,
            minute,
            second,
        }
    }

    #[test]
    fn the_r1_defaults_are_the_laws_template() {
        // Pinned at compile time: flipping either is a deliberate, reviewed edit (risk R1).
        const { assert!(!LINK_TIME_WITH_SECONDS) };
        const { assert!(!LINK_MAC_ON_ONLINE) };
        let link = check_link(
            "1",
            &DocNumber::Online("2".into()),
            &at(10, 51, 40),
            1,
            Some(HASH),
        );
        assert!(
            link.contains("&time=1051&") && !link.contains("mac="),
            "{link}"
        );
    }

    #[test]
    fn online_link_has_no_mac_even_when_the_hash_is_known() {
        let link = check_link(
            "1234567890",
            &DocNumber::Online("987654321".into()),
            &at(10, 51, 40),
            12600,
            Some(HASH),
        );
        assert_eq!(
            link,
            "https://cabinet.tax.gov.ua/cashregs/check?id=987654321&date=20261205&time=1051&fn=1234567890&sm=126.00"
        );
    }

    #[test]
    fn offline_link_carries_the_offline_number_and_the_mac() {
        let link = check_link(
            "1234567890",
            &DocNumber::Offline("4321.1.1234".into()),
            &at(9, 5, 7),
            5,
            Some(HASH),
        );
        assert_eq!(
            link,
            format!(
                "https://cabinet.tax.gov.ua/cashregs/check?id=4321.1.1234&date=20261205&time=0905&fn=1234567890&sm=0.05&mac={HASH}"
            )
        );
    }

    #[test]
    fn offline_link_without_a_hash_has_no_mac() {
        let link = check_link(
            "1234567890",
            &DocNumber::Offline("1".into()),
            &at(9, 5, 7),
            100,
            None,
        );
        assert!(!link.contains("mac="), "{link}");
    }

    #[test]
    fn sum_keeps_kopecks_and_has_no_thousands_separator() {
        let link = |kop| check_link("1", &DocNumber::Online("2".into()), &at(0, 0, 0), kop, None);
        assert!(link(12345).ends_with("&sm=123.45"));
        assert!(link(123456789).ends_with("&sm=1234567.89"));
        assert!(link(100).ends_with("&sm=1.00"));
    }

    #[test]
    fn midnight_is_0000_and_the_date_is_the_documents_own() {
        let link = check_link(
            "1",
            &DocNumber::Online("2".into()),
            &LocalDateTime {
                year: 2027,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 59,
            },
            1,
            None,
        );
        assert!(link.contains("&date=20270101&time=0000&"), "{link}");
    }

    #[test]
    fn the_time_constant_switches_to_seconds() {
        let n = DocNumber::Online("2".into());
        let link = build("1", &n, &at(10, 51, 40), 1, None, true, false);
        assert!(link.contains("&time=105140&"), "{link}");
    }

    #[test]
    fn the_mac_flag_adds_mac_to_an_online_link() {
        let n = DocNumber::Online("2".into());
        let link = build("1", &n, &at(10, 51, 40), 1, Some(HASH), false, true);
        assert!(link.ends_with(&format!("&mac={HASH}")), "{link}");
        let without = build("1", &n, &at(10, 51, 40), 1, None, false, true);
        assert!(!without.contains("mac="), "{without}");
    }

    #[test]
    fn a_garbled_value_cannot_break_the_query() {
        let link = check_link(
            "12 34",
            &DocNumber::Online("a&b=ї".into()),
            &at(1, 2, 3),
            1,
            None,
        );
        assert!(
            link.contains("?id=a%26b%3D%D1%97&") && link.contains("&fn=12%2034&"),
            "{link}"
        );
    }
}
