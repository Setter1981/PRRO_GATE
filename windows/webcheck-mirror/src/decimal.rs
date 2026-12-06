//! Exact conversion of WebCheck's decimal strings (hryvnias, quantities) to the gateway's
//! integers (kopecks, thousandths). No floating point anywhere.

/// Why a decimal string could not be converted.
#[derive(Debug, PartialEq, Eq)]
pub enum DecimalError {
    /// Empty or whitespace only.
    Empty,
    /// Not a plain decimal number.
    NotANumber,
    /// Negative.
    Negative,
    /// More significant fraction digits than the target unit can hold.
    TooPrecise,
    /// Does not fit.
    Overflow,
}

/// Parse `text` as a non-negative decimal and return it multiplied by `10^scale`.
///
/// Accepts `.` or `,` as the decimal separator (WebCheck accepts both, depending on the PC's
/// regional settings). Fraction digits beyond `scale` are accepted only when they are zeros:
/// WebCheck would round `12.505`, and which way it rounds is not something to guess at.
pub fn parse_scaled(text: &str, scale: u32) -> Result<u64, DecimalError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(DecimalError::Empty);
    }
    if text.starts_with('-') {
        return Err(DecimalError::Negative);
    }
    let text = text.strip_prefix('+').unwrap_or(text);
    let (whole, fraction) = match text.find(['.', ',']) {
        Some(at) => (&text[..at], &text[at + 1..]),
        None => (text, ""),
    };
    if whole.is_empty() && fraction.is_empty() {
        return Err(DecimalError::NotANumber);
    }
    if !whole.bytes().all(|b| b.is_ascii_digit()) || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DecimalError::NotANumber);
    }
    let scale = scale as usize;
    let (kept, dropped) = if fraction.len() > scale {
        fraction.split_at(scale)
    } else {
        (fraction, "")
    };
    if dropped.bytes().any(|b| b != b'0') {
        return Err(DecimalError::TooPrecise);
    }
    let mut value: u64 = 0;
    let digits = whole
        .bytes()
        .chain(kept.bytes())
        .chain(std::iter::repeat_n(b'0', scale - kept.len()));
    for digit in digits {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(u64::from(digit - b'0')))
            .ok_or(DecimalError::Overflow)?;
    }
    Ok(value)
}

/// Hryvnias as text → kopecks.
pub fn kopecks(text: &str) -> Result<u64, DecimalError> {
    parse_scaled(text, 2)
}

/// A quantity as text → thousandths.
pub fn milli(text: &str) -> Result<u64, DecimalError> {
    parse_scaled(text, 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_and_fractional_amounts_convert_exactly() {
        assert_eq!(kopecks("12.50"), Ok(1250));
        assert_eq!(kopecks("12,5"), Ok(1250));
        assert_eq!(kopecks("12"), Ok(1200));
        assert_eq!(kopecks("0.07"), Ok(7));
        assert_eq!(kopecks(".5"), Ok(50));
        assert_eq!(kopecks("5."), Ok(500));
        assert_eq!(kopecks(" +3.10 "), Ok(310));
        assert_eq!(kopecks("0"), Ok(0));
        assert_eq!(milli("1"), Ok(1000));
        assert_eq!(milli("0.357"), Ok(357));
        assert_eq!(milli("2,5"), Ok(2500));
    }

    #[test]
    fn extra_fraction_digits_are_accepted_only_when_they_are_zeros() {
        assert_eq!(kopecks("12.500"), Ok(1250));
        assert_eq!(kopecks("12.5000000"), Ok(1250));
        assert_eq!(kopecks("12.505"), Err(DecimalError::TooPrecise));
        assert_eq!(kopecks("0.001"), Err(DecimalError::TooPrecise));
        assert_eq!(milli("0.3571"), Err(DecimalError::TooPrecise));
        assert_eq!(milli("0.3570"), Ok(357));
    }

    #[test]
    fn what_is_not_a_plain_non_negative_number_is_refused() {
        assert_eq!(kopecks(""), Err(DecimalError::Empty));
        assert_eq!(kopecks("   "), Err(DecimalError::Empty));
        assert_eq!(kopecks("-1.00"), Err(DecimalError::Negative));
        assert_eq!(kopecks("abc"), Err(DecimalError::NotANumber));
        assert_eq!(kopecks("1.2.3"), Err(DecimalError::NotANumber));
        assert_eq!(kopecks("1 000.00"), Err(DecimalError::NotANumber));
        assert_eq!(kopecks("1e3"), Err(DecimalError::NotANumber));
        assert_eq!(kopecks("."), Err(DecimalError::NotANumber));
        assert_eq!(kopecks("12.5₴"), Err(DecimalError::NotANumber));
    }

    #[test]
    fn a_number_that_does_not_fit_is_an_overflow_not_a_wrap() {
        assert_eq!(kopecks("184467440737095516.15"), Ok(u64::MAX));
        assert_eq!(
            kopecks("184467440737095516.16"),
            Err(DecimalError::Overflow)
        );
        assert_eq!(
            kopecks("99999999999999999999999"),
            Err(DecimalError::Overflow)
        );
    }
}
