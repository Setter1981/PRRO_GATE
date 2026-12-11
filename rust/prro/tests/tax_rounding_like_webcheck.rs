//! Tax amounts are rounded the way WebCheck rounds them (operator ruling 2026-12-07).
//!
//! WebCheck does not round half-up in one step: it re-formats the amount digit by digit from
//! nine decimals down to two, so a fraction from 0.4444444445 of a kopeck up already rounds up
//! (`xml::calc_tax`, `round_like_webcheck`). The reference here is not our own arithmetic but
//! WebCheck's, re-run on the real .NET Framework — `tests/goldens/webcheck_tax_rounding.tsv`.

use prro::xml::calc_tax;

/// `(rate_bps, sum_kopecks, tax_kopecks)` as WebCheck computes them.
fn webcheck_vectors() -> Vec<(i64, i64, i64)> {
    include_str!("goldens/webcheck_tax_rounding.tsv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(|line| {
            let mut fields = line
                .split('\t')
                .map(|f| f.parse::<i64>().expect("a number"));
            let row = (
                fields.next().expect("rate"),
                fields.next().expect("sum"),
                fields.next().expect("tax"),
            );
            assert!(fields.next().is_none(), "three columns: {line}");
            row
        })
        .collect()
}

fn vat(sum_kop: i64, rate_bps: i64) -> i64 {
    calc_tax(sum_kop, rate_bps as f64 / 100.0, 0.0, 0)
        .expect("a valid rate")
        .0
}

#[test]
fn every_webcheck_vector_is_reproduced_to_the_kopeck() {
    let vectors = webcheck_vectors();
    assert!(
        vectors.len() > 2000,
        "the reference file is there: {}",
        vectors.len()
    );
    let wrong: Vec<_> = vectors
        .iter()
        .filter(|(rate, sum, tax)| vat(*sum, *rate) != *tax)
        .take(10)
        .collect();
    assert!(
        wrong.is_empty(),
        "(rate_bps, sum, webcheck's tax) not reproduced: {wrong:?}"
    );
}

#[test]
fn the_reference_covers_what_tells_the_rounding_rules_apart() {
    let vectors = webcheck_vectors();
    for rate in [2000, 700, 1400, 500, 750] {
        assert!(vectors.iter().any(|(r, _, _)| *r == rate), "rate {rate}");
    }
    assert!(
        vectors.iter().any(|(_, sum, _)| *sum > 10_000_000_000_000),
        "large sums"
    );
    // 0.15 at 20% is exactly 2.5 kopecks: half-to-even says 2, WebCheck 3.
    assert!(vectors.contains(&(2000, 15, 3)));
    // 0.07 at 7% is 0.458 of a kopeck: one-step half-up says 0, WebCheck 1.
    assert!(vectors.contains(&(700, 7, 1)));
}

#[test]
fn an_exact_half_kopeck_rounds_up_not_to_even() {
    assert_eq!(vat(15, 2000), 3); // 2.5
    assert_eq!(vat(27, 2000), 5); // 4.5
    assert_eq!(vat(9, 2000), 2); // 1.5 — the same under both rules
    assert_eq!(vat(3, 2000), 1); // 0.5
}

#[test]
fn the_cascade_rounds_up_from_just_under_half() {
    // 7/107 × 7 = 0.4579…: carried up digit by digit (0.458 → 0.46 → 0.5 → 1).
    assert_eq!(vat(7, 700), 1);
    // 4 × 14/114 = 0.4912…
    assert_eq!(vat(4, 1400), 1);
    // 6 × 7/107 = 0.3925…: stays down.
    assert_eq!(vat(6, 700), 0);
    // 0.4444… is the edge: 4/9 of a kopeck stays down, the next representable step is up.
    // 100 × 20/120 = 16.67 — an ordinary case is untouched.
    assert_eq!(vat(100, 2000), 17);
    assert_eq!(vat(12_000, 2000), 2_000);
    assert_eq!(vat(0, 2000), 0);
}

#[test]
fn excise_inside_the_price_is_rounded_the_same_way_and_vat_follows_it() {
    // TXAL=2, 5% excise then 20% VAT (group ГА). 0.10: excise 10×5/105 = 0.476 → 1;
    // VAT on the amount less the UNROUNDED excise: (10 − 0.476)×20/120 = 1.587 → 2
    // (`tests/excise_vat_like_webcheck.rs`).
    assert_eq!(calc_tax(10, 20.0, 5.0, 2).unwrap(), (2, 1));
    // TXAL=1, excise on top: 10×5/100 = 0.5 → 1; VAT (10 + 1)×20/120 = 1.83 → 2.
    assert_eq!(calc_tax(10, 20.0, 5.0, 1).unwrap(), (2, 1));
    // 1.00, where adding and subtracting the excise give different VAT:
    // TXAL=2: excise 100×5/105 = 4.76 → 5; VAT (100 − 4.76)×20/120 = 15.87 → 16.
    assert_eq!(calc_tax(100, 20.0, 5.0, 2).unwrap(), (16, 5));
    // TXAL=1: excise 100×5/100 = 5; VAT (100 + 5)×20/120 = 17.5 → 18.
    assert_eq!(calc_tax(100, 20.0, 5.0, 1).unwrap(), (18, 5));
    // No excise rate: nothing — and no VAT rate: nothing.
    assert_eq!(calc_tax(15, 20.0, 0.0, 2).unwrap(), (3, 0));
    assert_eq!(calc_tax(15, 20.0, 0.0, 1).unwrap(), (3, 0));
    assert_eq!(calc_tax(100, 0.0, 5.0, 2).unwrap(), (0, 5));
    assert_eq!(calc_tax(100, 0.0, 5.0, 1).unwrap(), (0, 5));
    assert_eq!(calc_tax(100, 0.0, 0.0, 0).unwrap(), (0, 0));
}

#[test]
fn a_negative_sum_mirrors_the_positive_one() {
    assert_eq!(vat(-15, 2000), -3);
    assert_eq!(vat(-7, 700), -1);
    assert_eq!(calc_tax(-10, 20.0, 5.0, 2).unwrap(), (-2, -1));
}
