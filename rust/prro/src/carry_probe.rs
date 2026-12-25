//! A THROW-AWAY probe of the mutation gate's carry-over. It must NEVER be merged: nothing in the
//! gateway uses it. It exists so that a pull request holds a few mutants, one of which no test
//! kills in its first round (docs/mutation/README.md, "A repeat round").

/// The price of `quantity` units plus a fee.
pub fn total(price: u64, quantity: u64, fee: u64) -> u64 {
    price * quantity + fee
}

/// Whether neither amount is zero.
pub fn neither_zero(a: u64, b: u64) -> bool {
    a != 0 && b != 0
}
