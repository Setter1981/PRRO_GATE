//! Code 128: the symbols of a bar code the service draws itself, and the data as a printer that draws
//! it takes it. The data is ASCII, space to `~`: other data is refused when a request is read.

/// Each symbol by its value, 0 to 106: the widths of its bars and spaces in turn, a bar first. The
/// last one, the stop, has one bar more.
#[rustfmt::skip]
const SYMBOLS: [&[u8]; 107] = [
    b"212222", b"222122", b"222221", b"121223", b"121322", b"131222", b"122213", b"122312",
    b"132212", b"221213", b"221312", b"231212", b"112232", b"122132", b"122231", b"113222",
    b"123122", b"123221", b"223211", b"221132", b"221231", b"213212", b"223112", b"312131",
    b"311222", b"321122", b"321221", b"312212", b"322112", b"322211", b"212123", b"212321",
    b"232121", b"111323", b"131123", b"131321", b"112313", b"132113", b"132311", b"211313",
    b"231113", b"231311", b"112133", b"112331", b"132131", b"113123", b"113321", b"133121",
    b"313121", b"211331", b"231131", b"213113", b"213311", b"213131", b"311123", b"311321",
    b"331121", b"312113", b"312311", b"332111", b"314111", b"221411", b"431111", b"111224",
    b"111422", b"121124", b"121421", b"141122", b"141221", b"112214", b"112412", b"122114",
    b"122411", b"142112", b"142211", b"241211", b"221114", b"413111", b"241112", b"134111",
    b"111242", b"121142", b"121241", b"114212", b"124112", b"124211", b"411212", b"421112",
    b"421211", b"212141", b"214121", b"412121", b"111143", b"111341", b"131141", b"114113",
    b"114311", b"411113", b"411311", b"113141", b"114131", b"311141", b"411131", b"211412",
    b"211214", b"211232", b"2331112",
];

/// To code set C, from set B; and back.
const TO_C: u8 = 99;
const TO_B: u8 = 100;
const START_B: u8 = 104;
const START_C: u8 = 105;
const STOP: u8 = 106;

/// The blank paper a reader needs on each side, in modules.
pub const QUIET_MODULES: u32 = 10;

/// The values of the symbols of `data`, the start, the checksum and the stop included.
///
/// Set C has two digits a symbol, set B a character a symbol, and a change of the set takes a symbol
/// itself. So a run of digits goes in set C when it has 4 or more at the beginning or at the end of
/// the data, 6 or more in the middle, or when it is all the data and 2: no other choice of the sets
/// takes fewer symbols. An odd run leaves one digit to set B, as the standard's annex on the use of
/// the sets has it (written from memory): its last one at the beginning of the data, its first one
/// anywhere else.
fn symbols(data: &str) -> Vec<u8> {
    let mut rest = data.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(rest.len() + 3);
    let mut set = None;
    while !rest.is_empty() {
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        let (begins, ends) = (out.is_empty(), digits == rest.len());
        let enough = match (begins, ends) {
            (true, true) => digits == 2 || digits >= 4,
            (false, false) => digits >= 6,
            _ => digits >= 4,
        };
        let pairs = enough && (begins || digits % 2 == 0);
        let run = match (pairs, enough) {
            (true, _) => digits / 2 * 2,
            (false, true) => 1,
            (false, false) => digits.max(1),
        };
        let (run, next) = rest.split_at(run);
        if set != Some(pairs) {
            out.push(match (set, pairs) {
                (None, true) => START_C,
                (None, false) => START_B,
                (Some(_), true) => TO_C,
                (Some(_), false) => TO_B,
            });
            set = Some(pairs);
        }
        if pairs {
            out.extend(run.chunks(2).map(|d| (d[0] - b'0') * 10 + d[1] - b'0'));
        } else {
            out.extend(run.iter().map(|b| b - b' '));
        }
        rest = next;
    }
    out.push(checksum(&out));
    out.push(STOP);
    out
}

/// The check symbol of the start symbol and the data symbols after it.
fn checksum(symbols: &[u8]) -> u8 {
    let weighed = symbols.iter().enumerate();
    let sum: usize = weighed.map(|(i, v)| i.max(1) * usize::from(*v)).sum();
    (sum % 103) as u8
}

/// The bar code of `data`, module by module: `true` is a bar. Without the blank paper beside it.
pub fn modules(data: &str) -> Vec<bool> {
    let mut out = Vec::new();
    for symbol in symbols(data) {
        for (i, width) in SYMBOLS[usize::from(symbol)].iter().enumerate() {
            out.extend(std::iter::repeat_n(i % 2 == 0, usize::from(width - b'0')));
        }
    }
    out
}

/// `data` as `GS k` takes it (its function B): all of it in code set B, where `{` is written twice.
pub fn native(data: &str) -> Vec<u8> {
    format!("{{B{}", data.replace('{', "{{")).into_bytes()
}

/// The modules of the bar code a printer draws of [`native`] data: a start, a check symbol and one
/// for each character, 11 modules each, and the stop's 13.
pub fn native_modules(data: &str) -> u32 {
    11 * (data.len() as u32 + 2) + 13
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the standard says of every symbol: 11 modules, an even number of them dark, and no two
    /// alike. A digit written wrong in the table breaks one of these.
    #[test]
    fn the_table_holds_together() {
        let sum = |s: &[u8]| s.iter().map(|b| u32::from(b - b'0')).sum::<u32>();
        for s in &SYMBOLS[..106] {
            let bars: Vec<u8> = s.iter().copied().step_by(2).collect();
            assert_eq!((s.len(), sum(s), sum(&bars) % 2), (6, 11, 0));
        }
        assert_eq!(sum(SYMBOLS[106]), 13);
        let mut all = SYMBOLS.to_vec();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 107);
    }

    #[test]
    fn digits_go_in_pairs_where_that_is_shorter() {
        for (data, want) in [
            ("12", &[105, 12][..]),
            ("123", &[104, 17, 18, 19]),
            ("1234", &[105, 12, 34]),
            ("12345", &[105, 12, 34, 100, 21]),
            ("A", &[104, 33]),
            ("12A", &[104, 17, 18, 33]),
            ("0099A", &[105, 0, 99, 100, 33]),
            ("00991A", &[105, 0, 99, 100, 17, 33]),
            ("A123", &[104, 33, 17, 18, 19]),
            ("A1234", &[104, 33, 99, 12, 34]),
            ("A12345", &[104, 33, 17, 99, 23, 45]),
            ("A1234B", &[104, 33, 17, 18, 19, 20, 34]),
            ("A12345B", &[104, 33, 17, 18, 19, 20, 21, 34]),
            ("A123456B", &[104, 33, 99, 12, 34, 56, 100, 34]),
            ("A1234567B", &[104, 33, 17, 99, 23, 45, 67, 100, 34]),
        ] {
            let got = symbols(data);
            assert_eq!(&got[..got.len() - 2], want, "{data}");
            assert_eq!(got.last(), Some(&STOP), "{data}");
        }
    }

    /// The worked example of the standard's checksum, `PJJ123C`, and one of set C.
    #[test]
    fn the_checksum_is_weighed_by_the_place() {
        assert_eq!(checksum(&[103, 48, 42, 42, 17, 18, 19, 35]), 54);
        assert_eq!(checksum(&[105, 12, 34]), 82);
    }

    #[test]
    fn a_printer_gets_set_b_with_its_brace_twice() {
        assert_eq!(native("a{1"), b"{Ba{{1");
        assert_eq!(native_modules("a{1"), 11 * 5 + 13);
        assert_eq!(modules("a{x").len(), 11 * 5 + 13);
    }
}
