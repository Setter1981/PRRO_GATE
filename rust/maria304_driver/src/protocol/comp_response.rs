//! `COMP` response body builder.
//!
//! After a successful close-receipt, the driver streams a data frame
//! whose payload is the 4-byte opcode `COMP` followed by **exactly
//! 90 characters** of structured state: nine segments of ten digits.  1C
//! reads the first 10 chars and treats them as the fiscal check number;
//! the vendor's client computes the result of the close from the rest.
//!
//! # Layout (measured on a real device's answers)
//!
//! ```text
//! segment │ offset  │ meaning
//! 0       │  0..10  │ check number
//! 1       │ 10..20  │ sale total
//! 2       │ 20..30  │ taxes added on top of the sale
//! 3       │ 30..40  │ taxes included in the sale (all of them as one sum)
//! 4       │ 40..50  │ taxes that reduce the sale
//! 5       │ 50..60  │ return total
//! 6       │ 60..70  │ taxes added on top of the return
//! 7       │ 70..80  │ taxes included in the return (all of them as one sum)
//! 8       │ 80..90  │ taxes that reduce the return
//! ```
//!
//! Sums are in kopecks.  The included taxes (3, 7) are part of the totals
//! (1, 5), not additional money.
//!
//! The vendor's client (`Resonance.Internal.fiscal_receipt.Сумма_закрытого_чека`)
//! computes the close result as `|(s1 + s2 − s4) − (s5 + s6 − s8)|`: the
//! included taxes take no part in it.  For a document of ours — nothing
//! added on top, nothing taken off — it is `|sale_total − return_total|`.

use std::fmt;

/// Fixed width of the COMP body (after the 4-byte opcode).
pub const COMP_BODY_LEN: usize = 90;

/// Width of each structured segment inside the body.
pub const COMP_SEGMENT_LEN: usize = 10;

/// Number of segments: 9 × 10 = 90.
pub const COMP_SEGMENTS: usize = 9;

/// Builder for the COMP data frame body.
///
/// The final wire frame (opcode + body + framing) is produced by
/// [`Response::Data`][crate::protocol::responses::Response::Data];
/// this builder is responsible for the 90-char body only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompBuilder {
    /// Fiscal check number assigned by the gateway (decimal,
    /// zero-padded to 10 digits by the builder).
    pub check_number: u64,
    /// The sale total, in kopecks.
    pub sale_total_kopecks: u64,
    /// The return total, in kopecks.
    pub return_total_kopecks: u64,
    /// The taxes included in the sale total, as one sum.  A real device
    /// always fills it; ours is zero unless the caller knows it.
    pub sale_included_tax_kopecks: u64,
    /// The taxes included in the return total, as one sum (as above).
    pub return_included_tax_kopecks: u64,
}

impl CompBuilder {
    /// A body with the check number and the totals; the included taxes are
    /// zero (a real device fills them — see [`Self::with_included_tax`]).
    #[must_use]
    pub fn new(check_number: u64, sale_total_kopecks: u64, return_total_kopecks: u64) -> Self {
        Self {
            check_number,
            sale_total_kopecks,
            return_total_kopecks,
            sale_included_tax_kopecks: 0,
            return_included_tax_kopecks: 0,
        }
    }

    /// The same body with the taxes included in the sale and in the return,
    /// for a caller that knows them.
    #[must_use]
    pub fn with_included_tax(self, sale_kopecks: u64, return_kopecks: u64) -> Self {
        Self {
            sale_included_tax_kopecks: sale_kopecks,
            return_included_tax_kopecks: return_kopecks,
            ..self
        }
    }

    /// Produce the 90-char body (without the `COMP` opcode prefix).
    ///
    /// # Panics
    /// Never — every segment is formatted via `"{:010}"` which is
    /// bounded at 10 chars for any `u64`, and there are exactly
    /// `COMP_SEGMENTS` segments.
    #[must_use]
    pub fn to_body(&self) -> String {
        let segments: [u64; COMP_SEGMENTS] = [
            self.check_number,
            self.sale_total_kopecks,
            0, // taxes on top of the sale: the gateway has none
            self.sale_included_tax_kopecks,
            0, // taxes that reduce the sale: none
            self.return_total_kopecks,
            0, // on top of the return: none
            self.return_included_tax_kopecks,
            0, // that reduce the return: none
        ];
        let mut out = String::with_capacity(COMP_BODY_LEN);
        for s in segments {
            let _ = fmt::Write::write_fmt(&mut out, format_args!("{s:010}"));
        }
        // No assertion on `out.len()` — oversize (>10-digit) segments
        // are allowed to produce a longer body as a diagnostic signal.
        // See `oversize_check_number_overflows_into_neighbour_segment`.
        out
    }

    /// Produce the full data-frame payload: `"COMP" + body`.
    ///
    /// This is the string that goes into [`Response::Data`].
    #[must_use]
    pub fn to_wire_payload(&self) -> String {
        let mut s = String::with_capacity(4 + COMP_BODY_LEN);
        s.push_str("COMP");
        s.push_str(&self.to_body());
        s
    }

    /// Inverse of [`Self::to_body`] — parse a 90-char body back.
    ///
    /// Returns `None` if the input length is not exactly `COMP_BODY_LEN`
    /// or if one of the segments it reads fails to parse as a base-10 `u64`.
    #[must_use]
    pub fn parse_body(body: &str) -> Option<Self> {
        if body.len() != COMP_BODY_LEN {
            return None;
        }
        let segment = |index: usize| {
            let offset = index * COMP_SEGMENT_LEN;
            body.get(offset..offset + COMP_SEGMENT_LEN)?
                .parse::<u64>()
                .ok()
        };
        Some(Self {
            check_number: segment(0)?,
            sale_total_kopecks: segment(1)?,
            sale_included_tax_kopecks: segment(3)?,
            return_total_kopecks: segment(5)?,
            return_included_tax_kopecks: segment(7)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_is_exactly_90_chars() {
        let b = CompBuilder::new(1, 2, 3).to_body();
        assert_eq!(b.len(), COMP_BODY_LEN);
    }

    #[test]
    fn wire_payload_is_94_chars_opcode_plus_body() {
        let p = CompBuilder::new(0, 0, 0).to_wire_payload();
        assert_eq!(p.len(), 4 + COMP_BODY_LEN);
        assert!(p.starts_with("COMP"));
    }

    #[test]
    fn first_segment_is_zero_padded_check_number() {
        let b = CompBuilder::new(42, 0, 0).to_body();
        assert_eq!(&b[..COMP_SEGMENT_LEN], "0000000042");
    }

    #[test]
    fn sale_and_return_totals_land_in_documented_offsets() {
        let b = CompBuilder::new(1, 1_234_567, 890)
            .with_included_tax(205_761, 148)
            .to_body();
        assert_eq!(&b[0..10], "0000000001");
        assert_eq!(&b[10..20], "0001234567"); // sale total → seg 1
        assert_eq!(&b[20..30], "0000000000");
        assert_eq!(&b[30..40], "0000205761"); // tax included in the sale → seg 3
        assert_eq!(&b[40..50], "0000000000");
        assert_eq!(&b[50..60], "0000000890"); // return total → seg 5
        assert_eq!(&b[60..70], "0000000000");
        assert_eq!(&b[70..80], "0000000148"); // tax included in the return → seg 7
        assert_eq!(&b[80..90], "0000000000");
    }

    /// Bodies shaped like a real device's (invented numbers): a sale with tax
    /// in it has a non-zero segment 3 and returns nothing.
    #[test]
    fn a_devices_answer_is_read_by_its_own_layout() {
        let sale = concat!(
            "0000004242", // check number
            "0000012000", // sale total
            "0000000000",
            "0000002000", // tax included in the sale
            "0000000000",
            "0000000000", // return total
            "0000000000",
            "0000000000",
            "0000000000",
        );
        let parsed = CompBuilder::parse_body(sale).expect("a sale reads");
        assert_eq!(parsed.check_number, 4242);
        assert_eq!(parsed.sale_total_kopecks, 12_000);
        assert_eq!(
            parsed.return_total_kopecks, 0,
            "the tax in a sale is not a return"
        );
        assert_eq!(parsed.sale_included_tax_kopecks, 2_000);
        assert_eq!(parsed.return_included_tax_kopecks, 0);

        let ret = concat!(
            "0000004243",
            "0000000000",
            "0000000000",
            "0000000000",
            "0000000000",
            "0000006000", // return total
            "0000000000",
            "0000001000", // tax included in the return
            "0000000000",
        );
        let parsed = CompBuilder::parse_body(ret).expect("a return reads");
        assert_eq!(parsed.check_number, 4243);
        assert_eq!(parsed.sale_total_kopecks, 0);
        assert_eq!(parsed.return_total_kopecks, 6_000);
        assert_eq!(parsed.sale_included_tax_kopecks, 0);
        assert_eq!(parsed.return_included_tax_kopecks, 1_000);
    }

    #[test]
    fn max_u64_check_number_stays_within_10_chars_when_plausible() {
        // Real check numbers never exceed 10 digits (DPS caps fiscal
        // numbers well below 9 999 999 999).  Test the max legal value.
        let max10: u64 = 9_999_999_999;
        let b = CompBuilder::new(max10, 0, 0).to_body();
        assert_eq!(&b[..COMP_SEGMENT_LEN], "9999999999");
    }

    #[test]
    fn oversize_check_number_overflows_into_neighbour_segment() {
        // If Python ever returns >10-digit, the `:010` format pads but
        // does NOT truncate.  We accept the overflow as a diagnostic
        // signal — the frame will fail 1C's own parser and the bridge
        // will see an error.  This test documents the behaviour so it
        // does not silently regress.
        let over = 10_000_000_000u64; // 11 digits
        let b = CompBuilder::new(over, 0, 0).to_body();
        assert!(
            b.len() > COMP_BODY_LEN,
            "oversized input should surface as longer body"
        );
    }

    #[test]
    fn roundtrip_via_parse_recovers_populated_fields() {
        let original = CompBuilder::new(4242, 55_500, 10_000).with_included_tax(9_250, 1_667);
        assert_eq!(
            CompBuilder::parse_body(&original.to_body()),
            Some(original)
        );
    }

    #[test]
    fn parse_rejects_wrong_length_body() {
        assert_eq!(CompBuilder::parse_body(""), None);
        assert_eq!(CompBuilder::parse_body(&"0".repeat(89)), None);
        assert_eq!(CompBuilder::parse_body(&"0".repeat(91)), None);
    }

    #[test]
    fn parse_rejects_non_numeric_segments() {
        let mut b = CompBuilder::new(1, 2, 3).to_body();
        b.replace_range(0..1, "X");
        assert_eq!(CompBuilder::parse_body(&b), None);
    }

    /// The vendor's client: `|(s1 + s2 − s4) − (s5 + s6 − s8)|`, over the body
    /// as built.  The included taxes do not change it.
    #[test]
    fn dps_consistency_formula_holds_for_builder_output() {
        let b = CompBuilder::new(100, 5000, 1200)
            .with_included_tax(833, 200)
            .to_body();
        let s = |i: usize| b[i * 10..i * 10 + 10].parse::<i64>().expect("digits");
        let close = ((s(1) + s(2) - s(4)) - (s(5) + s(6) - s(8))).abs();
        assert_eq!(close, 3800);
    }
}
