//! Tests of the throw-away probe `prro::carry_probe` (never to be merged).

use prro::carry_probe::{neither_zero, total};

/// The fee is zero here, so `price * quantity - fee` passes too: that mutant survives on purpose.
#[test]
fn total_without_a_fee() {
    assert_eq!(total(3, 4, 0), 12);
}

#[test]
fn neither_zero_needs_both() {
    assert!(neither_zero(1, 1));
    assert!(!neither_zero(0, 1));
    assert!(!neither_zero(1, 0));
}

/// A fee that is not zero is added, not subtracted.
#[test]
fn total_with_a_fee() {
    assert_eq!(total(3, 4, 5), 17);
}
