//! The tax of a receipt of several lines in several tax groups: each group's tax is the
//! reference's rule (WebCheck's rounding, `tests/goldens/webcheck_tax_rounding.tsv`) applied to
//! THAT GROUP's base — the sum of its lines, after their own discounts — not the sum of the lines'
//! own rounded taxes (`services::write_path::tax_summary::derive_check_tax_summaries`).
//!
//! The group bases are taken from the reference file where the rounding rules tell apart:
//! WebCheck's amount differs from one-step half-up or from half-to-even there. Each base is split
//! into lines so that rounding line by line would give another amount.

use std::collections::HashMap;

use prro::services::write_path::tax_summary::{derive_check_tax_summaries, ResolvedTaxGroup};
use prro::xml::{
    calc_tax, AdjustmentMode, CheckItem, LineAdjustment, LineAdjustmentKind, TaxGroupSummary,
};

/// `(rate_bps, sum_kopecks, tax_kopecks)` as WebCheck computes them.
fn webcheck_vectors() -> Vec<(i64, i64, i64)> {
    include_str!("goldens/webcheck_tax_rounding.tsv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(|line| {
            let f: Vec<i64> = line
                .split('\t')
                .map(|f| f.parse().expect("a number"))
                .collect();
            assert_eq!(f.len(), 3, "{line}");
            (f[0], f[1], f[2])
        })
        .collect()
}

/// Is `(rate, sum, tax)` a vector where the rounding rules tell apart: WebCheck's tax differs
/// from one-step half-up of `sum × rate / (100 % + rate)`, or from half-to-even?
fn on_a_boundary(rate: i64, sum: i64, tax: i64) -> bool {
    let (num, den) = (
        i128::from(sum) * i128::from(rate),
        10_000 + i128::from(rate),
    );
    let (q, r) = (num / den, num % den);
    let half_up = if 2 * r >= den { q + 1 } else { q };
    let half_even = match (2 * r).cmp(&den) {
        std::cmp::Ordering::Greater => q + 1,
        std::cmp::Ordering::Equal => q + (q % 2),
        std::cmp::Ordering::Less => q,
    };
    i128::from(tax) != half_up || i128::from(tax) != half_even
}

/// The reference's boundary vectors of `rate`, smallest sum first (sums of at least 2 kopecks, so
/// that a base can be split into two lines).
fn boundary_vectors(rate: i64) -> Vec<(i64, i64)> {
    let mut v: Vec<(i64, i64)> = webcheck_vectors()
        .into_iter()
        .filter(|&(r, s, t)| r == rate && s >= 2 && on_a_boundary(r, s, t))
        .map(|(_, s, t)| (s, t))
        .collect();
    v.sort();
    assert!(
        v.len() >= 2,
        "the reference has boundary vectors at {rate} bps"
    );
    v
}

/// What the reference says for `(rate, sum)` (the sum must be in the file).
fn reference_tax(rate: i64, sum: i64) -> i64 {
    webcheck_vectors()
        .into_iter()
        .find(|&(r, s, _)| r == rate && s == sum)
        .map(|(_, _, t)| t)
        .unwrap_or_else(|| panic!("({rate}, {sum}) is in the reference"))
}

/// One line of the receipt in group `tx`, with a discount of `discount` kopecks if non-zero.
fn line(n: usize, tx: i64, sum: i64, discount: i64) -> CheckItem {
    CheckItem {
        code: format!("item-{n}"),
        name: format!("Item {n}"),
        price: sum,
        quantity: 1000,
        sum,
        tax_group_1: Some(tx),
        adjustments: if discount == 0 {
            Vec::new()
        } else {
            vec![LineAdjustment {
                kind: LineAdjustmentKind::Discount,
                sum: discount,
                mode: AdjustmentMode::Value,
                percent: None,
                name: None,
                privilege: None,
                tax_code: None,
            }]
        },
        ..CheckItem::default()
    }
}

/// The three groups of the receipt: (tx, rate in basis points).
const GROUPS: [(i64, i64); 3] = [(1, 2000), (2, 700), (3, 1400)];

fn tax_groups() -> HashMap<i64, ResolvedTaxGroup> {
    GROUPS
        .iter()
        .map(|&(tx, rate)| {
            (
                tx,
                ResolvedTaxGroup {
                    tx,
                    txpr: rate as f64 / 100.0,
                    dtpr: 0.0,
                    txal: 0,
                    txty: 0,
                },
            )
        })
        .collect()
}

fn by_group(summaries: &[TaxGroupSummary]) -> HashMap<i64, i64> {
    summaries.iter().map(|s| (s.tx, s.txsm)).collect()
}

/// WebCheck's own amount for a single line of `sum` at `rate` (the gateway's `calc_tax`, which
/// reproduces the reference file to the kopeck — `tax_rounding_like_webcheck.rs`).
fn line_tax(rate: i64, sum: i64) -> i64 {
    calc_tax(sum, rate as f64 / 100.0, 0.0, 0).unwrap().0
}

#[test]
fn each_group_s_tax_is_the_reference_rule_on_that_group_s_base() {
    let mut items = Vec::new();
    let mut expected = HashMap::new();
    let mut line_by_line_differs = false;
    // The lines of the groups interleaved: a, b of group 1, a, b of group 2, … in turn.
    let mut halves = Vec::new();
    for &(tx, rate) in &GROUPS {
        let (base, tax) = boundary_vectors(rate)[0];
        let a = base / 2;
        let b = base - a;
        halves.push((tx, a, b));
        expected.insert(tx, tax);
        assert_eq!(reference_tax(rate, base), tax);
        line_by_line_differs |= line_tax(rate, a) + line_tax(rate, b) != tax;
    }
    for (n, &(tx, a, _)) in halves.iter().enumerate() {
        items.push(line(2 * n, tx, a, 0));
    }
    for (n, &(tx, _, b)) in halves.iter().enumerate() {
        items.push(line(2 * n + 1, tx, b, 0));
    }
    assert!(
        line_by_line_differs,
        "the receipt tells group rounding from line rounding: {halves:?}"
    );

    let got = by_group(&derive_check_tax_summaries(&items, &tax_groups()).unwrap());
    assert_eq!(got, expected, "lines {halves:?}");
}

#[test]
fn with_a_line_discount_the_group_s_base_is_its_sum_after_the_discount() {
    const EXTRA: i64 = 100;
    let mut items = Vec::new();
    let mut expected = HashMap::new();
    let mut undiscounted = HashMap::new();
    for (n, &(tx, rate)) in GROUPS.iter().enumerate() {
        // The group's base AFTER the discount is a boundary vector; its second line carries
        // EXTRA more and a discount of EXTRA.
        let (base, tax) = boundary_vectors(rate)[1];
        let a = base / 2;
        let b = base - a;
        items.push(line(2 * n, tx, a, 0));
        items.push(line(2 * n + 1, tx, b + EXTRA, EXTRA));
        expected.insert(tx, tax);
        undiscounted.insert(tx, line_tax(rate, base + EXTRA));
    }
    let got = by_group(&derive_check_tax_summaries(&items, &tax_groups()).unwrap());
    assert_eq!(got, expected, "the base is after the discount");
    assert_ne!(
        got, undiscounted,
        "the discount moves the tax (the list price's tax would differ)"
    );

    // Without the discount the base is the list sum.
    let plain: Vec<CheckItem> = items
        .iter()
        .cloned()
        .map(|mut i| {
            i.adjustments.clear();
            i
        })
        .collect();
    assert_eq!(
        by_group(&derive_check_tax_summaries(&plain, &tax_groups()).unwrap()),
        undiscounted
    );
}
