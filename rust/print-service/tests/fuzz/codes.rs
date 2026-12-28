//! What a reader makes of a code that is a picture on paper: the dots held against a QR code's
//! modules, and the bars of a Code 128 read back into the data. The table of the symbols is written
//! down from the standard in dots, not in widths as the service has it.

use crate::common::{ok, Verdict};
use crate::paper::Dots;

/// The blank paper beside a QR code and a bar code, in modules.
pub const QR_QUIET: usize = 4;
pub const BARCODE_QUIET: usize = 10;

/// That a picture has `height` rows of `width` dots in the middle of the paper, each as `dark` says
/// by its column and row, and is blank everywhere else. `unit`: the dots a picture is made longer
/// by, across and down, because its command counts them so.
pub fn is_centred(
    picture: &Dots,
    size: (usize, usize),
    paper: usize,
    unit: (usize, usize),
    dark: impl Fn(usize, usize) -> bool,
) -> Verdict {
    ok(size.0 <= paper, || format!("{} dots on {paper}", size.0))?;
    is_after(picture, size, (paper - size.0) / 2, unit, dark)
}

/// The same with `left` blank dots before it.
pub fn is_after(
    picture: &Dots,
    (width, height): (usize, usize),
    left: usize,
    unit: (usize, usize),
    dark: impl Fn(usize, usize) -> bool,
) -> Verdict {
    let across = (left + width).next_multiple_of(unit.0);
    let down = height.next_multiple_of(unit.1);
    let sizes = (picture.len(), picture.iter().map(Vec::len).max());
    ok(sizes == (down, Some(across)), || {
        format!("rows and dots {sizes:?}, not {down} and {across}")
    })?;
    for (y, row) in picture.iter().enumerate() {
        for (x, dot) in row.iter().enumerate() {
            let inside = (left..left + width).contains(&x) && y < height;
            ok(*dot == (inside && dark(x - left, y)), || {
                format!("the dot {x}, {y} is black: {dot}; the code begins at {left}")
            })?;
        }
    }
    Ok(())
}

/// The modules of the symbols 0 to 105.
#[rustfmt::skip]
const SYMBOLS: [&str; 106] = [
    "11011001100", "11001101100", "11001100110", "10010011000", "10010001100", "10001001100",
    "10011001000", "10011000100", "10001100100", "11001001000", "11001000100", "11000100100",
    "10110011100", "10011011100", "10011001110", "10111001100", "10011101100", "10011100110",
    "11001110010", "11001011100", "11001001110", "11011100100", "11001110100", "11101101110",
    "11101001100", "11100101100", "11100100110", "11101100100", "11100110100", "11100110010",
    "11011011000", "11011000110", "11000110110", "10100011000", "10001011000", "10001000110",
    "10110001000", "10001101000", "10001100010", "11010001000", "11000101000", "11000100010",
    "10110111000", "10110001110", "10001101110", "10111011000", "10111000110", "10001110110",
    "11101110110", "11010001110", "11000101110", "11011101000", "11011100010", "11011101110",
    "11101011000", "11101000110", "11100010110", "11101101000", "11101100010", "11100011010",
    "11101111010", "11001000010", "11110001010", "10100110000", "10100001100", "10010110000",
    "10010000110", "10000101100", "10000100110", "10110010000", "10110000100", "10011010000",
    "10011000010", "10000110100", "10000110010", "11000010010", "11001010000", "11110111010",
    "11000010100", "10001111010", "10100111100", "10010111100", "10010011110", "10111100100",
    "10011110100", "10011110010", "11110100100", "11110010100", "11110010010", "11011011110",
    "11011110110", "11110110110", "10101111000", "10100011110", "10001011110", "10111101000",
    "10111100010", "11110101000", "11110100010", "10111011110", "10111101110", "11101011110",
    "11110101110", "11010000100", "11010010000", "11010011100",
];

const STOP: &str = "1100011101011";

/// Two digits a symbol, or a character a symbol.
#[derive(Clone, Copy, PartialEq)]
enum Set {
    B,
    C,
}

/// The runs of `data` that are digits only or have none.
fn runs(data: &str) -> impl Iterator<Item = &[u8]> {
    let alike = |a: &u8, b: &u8| a.is_ascii_digit() == b.is_ascii_digit();
    data.as_bytes().chunk_by(alike)
}

/// How many modules the bar code of `data` has: a run of digits of an even length is in set C, the
/// rest in set B, and which set it is, a symbol says at the beginning and at each change.
pub fn barcode_modules(data: &str) -> usize {
    let mut symbols = 0;
    let mut before = None;
    for run in runs(data) {
        let pairs = run[0].is_ascii_digit() && run.len().is_multiple_of(2);
        let (set, of_data) = if pairs {
            (Set::C, run.len() / 2)
        } else {
            (Set::B, run.len())
        };
        symbols += of_data + usize::from(before != Some(set));
        before = Some(set);
    }
    // And the check symbol.
    11 * (symbols + 1) + STOP.len()
}

/// The data of a bar code, by its modules from the first bar to the last.
pub fn barcode_data(modules: &[bool]) -> Result<String, String> {
    let dots: String = modules.iter().map(|m| if *m { '1' } else { '0' }).collect();
    let wrong = |why: String| format!("{why}: {dots}");
    let body = dots.strip_suffix(STOP);
    let body = body.ok_or_else(|| wrong("no stop at the end".into()))?;
    let mut values = Vec::new();
    for symbol in body.as_bytes().chunks(11) {
        let value = SYMBOLS.iter().position(|s| s.as_bytes() == symbol);
        values.push(value.ok_or_else(|| wrong(format!("no symbol at {}", values.len())))?);
    }
    let check = values.pop().ok_or_else(|| wrong("no symbols".into()))?;
    let weighed = values.iter().enumerate().map(|(i, v)| i.max(1) * v);
    let sum = weighed.sum::<usize>() % 103;
    ok(check == sum, || {
        wrong(format!("the check symbol is {check}, not {sum}"))
    })?;
    let mut set = match values.first() {
        Some(104) => Set::B,
        Some(105) => Set::C,
        first => Err(wrong(format!("begins with the symbol {first:?}")))?,
    };
    let mut data = String::new();
    for value in &values[1..] {
        match (set, *value) {
            (Set::B, v @ 0..=94) => data.push(char::from(b' ' + v as u8)),
            (Set::B, 99) => set = Set::C,
            (Set::C, v @ 0..=99) => data += &format!("{v:02}"),
            (Set::C, 100) => set = Set::B,
            (_, v) => Err(wrong(format!("the symbol {v} is not for data")))?,
        }
    }
    Ok(data)
}

/// The standard's own example, one with a change of the set, and wrong ones: in the check symbol, at
/// the beginning, a symbol that is no data.
#[test]
fn a_bar_code_is_read_back() {
    let bars = |values: &[usize]| -> Vec<bool> {
        let symbols: String = values.iter().map(|v| SYMBOLS[*v]).collect();
        (symbols + STOP).chars().map(|c| c == '1').collect()
    };
    // `PJJ123C` in set B: 104 + 48 + 2·42 + 3·42 + 4·17 + 5·18 + 6·19 + 7·35 = 879, and 879 = 8·103 + 55.
    let right = [104, 48, 42, 42, 17, 18, 19, 35, 55];
    assert_eq!(barcode_data(&bars(&right)).unwrap(), "PJJ123C");
    assert_eq!(barcode_modules("PJJ123C"), bars(&right).len());
    // `12A`: 105 + 12 + 2·100 + 3·33 = 416 = 4·103 + 4.
    let both = [105, 12, 100, 33, 4];
    assert_eq!(barcode_data(&bars(&both)).unwrap(), "12A");
    assert_eq!(barcode_modules("12A"), bars(&both).len());
    for wrong in [&[104, 48, 50][..], &[48, 48], &[105, 101, 0]] {
        assert!(barcode_data(&bars(wrong)).is_err(), "{wrong:?}");
    }
}
