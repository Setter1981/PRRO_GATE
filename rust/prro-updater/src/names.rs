//! The shapes of the words and paths a kit manifest, a record and the configuration may carry
//! (design §3.2, §4.3, §9.2) — each a pure check with the reason a person reads.

use prro_release_trust::{from_hex, Version};

/// A token of `a-z`, `0-9` and `-`, at least one character: a component's `id` (the same as
/// the heartbeat's `component`), an `instance`, a `channel`, a unit's `type`, `managed_by`.
pub fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A variant key: an opaque token, normally a target triple (`x86_64-pc-windows-gnu`,
/// `i686-win7-windows-gnu`): `a-z`, `0-9`, `_`, `.` and `-`, at least one character.
pub fn is_variant(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.' || b == b'-'
        })
}

/// At most this many segments in a descriptor's `path` (§9.2).
pub const MAX_PATH_SEGMENTS: usize = 4;

/// The names Windows gives to devices, in any case and with any extension (`nul.txt` is the
/// device too).
const DEVICE_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com0", "com1", "com2", "com3", "com4", "com5", "com6", "com7",
    "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// One segment of a path, or a bare file name (§9.2): `A-Z a-z 0-9 . _ -`, not ending with a
/// dot (which also refuses `.` and `..`; a space is not a segment character at all, so a
/// trailing space cannot occur), not a device name.
pub fn segment_problem(segment: &str) -> Option<String> {
    if segment.is_empty() {
        return Some("an empty segment (a leading, trailing or doubled /)".into());
    }
    if !segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    {
        return Some(format!(
            "the segment {segment:?} has a character other than A-Z a-z 0-9 . _ -"
        ));
    }
    if segment.ends_with('.') {
        return Some(format!(
            "the segment {segment:?} ends with a dot (no . or .., no trailing dot)"
        ));
    }
    let base = segment.split('.').next().unwrap_or(segment);
    if DEVICE_NAMES.contains(&base.to_ascii_lowercase().as_str()) {
        return Some(format!("the segment {segment:?} is a device name"));
    }
    None
}

/// A descriptor's `path` (§9.2): relative, `/`-separated, each segment by
/// [`segment_problem`], at most [`MAX_PATH_SEGMENTS`] segments. (A leading `/` is an empty
/// first segment; a drive or a `\` is a character no segment may hold.)
pub fn path_problem(path: &str) -> Option<String> {
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() > MAX_PATH_SEGMENTS {
        return Some(format!(
            "the path {path:?} has {} segments; at most {MAX_PATH_SEGMENTS}",
            segments.len()
        ));
    }
    segments
        .into_iter()
        .find_map(segment_problem)
        .map(|why| format!("the path {path:?}: {why}"))
}

/// A variant's `url` (§3.2): a bare file name beside the manifest — one segment.
pub fn url_problem(url: &str) -> Option<String> {
    segment_problem(url).map(|why| format!("the url {url:?} is not a bare file name: {why}"))
}

/// A build identity (§3.2): `<MAJOR.MINOR.PATCH>+<fingerprint>`, the fingerprint of `a-z`,
/// `0-9` and `.` (a commit, `.dirty`, `unknown` — what the programs' build identity writes).
/// Compared for equality only, never ordered.
pub fn build_problem(build: &str) -> Option<String> {
    let Some((number, fingerprint)) = build.split_once('+') else {
        return Some(format!("the build {build:?} is not <number>+<fingerprint>"));
    };
    if number.parse::<Version>().is_err() {
        return Some(format!(
            "the build {build:?}: {number:?} is not a MAJOR.MINOR.PATCH number"
        ));
    }
    let fingerprint_ok = !fingerprint.is_empty()
        && fingerprint
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.');
    if !fingerprint_ok {
        return Some(format!(
            "the build {build:?}: the fingerprint is not a-z, 0-9 and ."
        ));
    }
    None
}

/// The fingerprint part of a valid build identity (after the `+`).
pub fn fingerprint_of(build: &str) -> &str {
    build.split_once('+').map_or("", |(_, f)| f)
}

/// A SHA-256 written as 64 hex digits.
pub fn sha256_from_hex(hex: &str) -> Option<[u8; 32]> {
    from_hex::<32>(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_lower_case_letters_digits_and_dashes() {
        for good in ["a", "maria304-tap", "0", "-", "webcheck-mirror"] {
            assert!(is_token(good), "{good}");
        }
        for bad in ["", "A", "a_b", "a.b", "a b", "é", "a/b", "Maria304"] {
            assert!(!is_token(bad), "{bad}");
        }
    }

    #[test]
    fn a_variant_is_a_token_with_underscores_and_dots() {
        for good in [
            "x86_64-pc-windows-gnu",
            "i686-win7-windows-gnu",
            "a",
            "_",
            ".",
            "armv7-unknown-linux-gnueabihf",
            "z9",
        ] {
            assert!(is_variant(good), "{good}");
        }
        for bad in ["", "X86", "a b", "a/b", "a\\b", "a:b", "a+b"] {
            assert!(!is_variant(bad), "{bad}");
        }
    }

    /// Every allowed character class makes a good segment; anything else does not.
    #[test]
    fn a_segment_is_letters_digits_dot_underscore_dash() {
        for good in [
            "prro-updater.exe",
            "A",
            "z",
            "0",
            "9",
            "_",
            "-",
            "a.b",
            ".hidden",
            "maria304_tap.EXE",
            "console",
            "nul1",
            "com10",
            "lpt",
        ] {
            assert_eq!(segment_problem(good), None, "{good}");
        }
        for bad in ["a b", "a\\b", "c:", "a/b", "é", "a*", "a\t", "a\0"] {
            let why = segment_problem(bad).unwrap_or_else(|| panic!("{bad:?} accepted"));
            assert!(why.contains("a character other than"), "{bad:?}: {why}");
        }
        assert_eq!(
            segment_problem(""),
            Some("an empty segment (a leading, trailing or doubled /)".into())
        );
    }

    /// No trailing dot — and so neither `.` nor `..`.
    #[test]
    fn a_segment_does_not_end_with_a_dot() {
        for bad in [".", "..", "a.", "prro.exe."] {
            let why = segment_problem(bad).unwrap_or_else(|| panic!("{bad:?} accepted"));
            assert!(why.contains("ends with a dot"), "{bad:?}: {why}");
        }
    }

    /// Every device name, in any case and with an extension, is refused; a longer name that
    /// merely starts like one is not.
    #[test]
    fn a_device_name_is_not_a_segment() {
        for name in DEVICE_NAMES {
            for form in [
                name.to_string(),
                name.to_ascii_uppercase(),
                format!("{name}.txt"),
                format!("{}.tar.gz", name.to_ascii_uppercase()),
            ] {
                let why = segment_problem(&form).unwrap_or_else(|| panic!("{form:?} accepted"));
                assert!(why.contains("device name"), "{form}: {why}");
            }
        }
        // COM0 and LPT0 are reserved too (Microsoft's "Naming Files, Paths, and Namespaces").
        assert_eq!(DEVICE_NAMES.len(), 24);
        assert!(DEVICE_NAMES.contains(&"com0") && DEVICE_NAMES.contains(&"lpt0"));
    }

    /// A relative path of up to four segments; a leading, trailing or doubled `/` is an empty
    /// segment; a drive or a backslash is a bad character; five segments are too many.
    #[test]
    fn a_path_is_relative_slash_separated_and_at_most_four_segments() {
        for good in ["prro.exe", "bin/prro.exe", "a/b/c/d", "A_1/b-2/c.3/d"] {
            assert_eq!(path_problem(good), None, "{good}");
        }
        let five = "a/b/c/d/e";
        assert_eq!(
            path_problem(five),
            Some(format!("the path {five:?} has 5 segments; at most 4"))
        );
        for (bad, why) in [
            ("/prro.exe", "empty segment"),
            ("bin/", "empty segment"),
            ("a//b", "empty segment"),
            ("", "empty segment"),
            ("C:/prro.exe", "a character other than"),
            ("bin\\prro.exe", "a character other than"),
            ("../prro.exe", "ends with a dot"),
            ("a/./b", "ends with a dot"),
            ("bin/NUL", "device name"),
        ] {
            let got = path_problem(bad).unwrap_or_else(|| panic!("{bad:?} accepted"));
            assert!(got.starts_with(&format!("the path {bad:?}: ")), "{got}");
            assert!(got.contains(why), "{bad:?}: {got}");
        }
    }

    /// A url is one segment: a name beside the manifest, never a path or an address.
    #[test]
    fn a_url_is_a_bare_file_name() {
        for good in ["mirror-5e6f7a8b-i686.exe", "a", &"ab".repeat(32)] {
            assert_eq!(url_problem(good), None, "{good}");
        }
        for bad in [
            "https://example.invalid/x.exe",
            "dir/x.exe",
            "..",
            "",
            "x y",
            "com1",
        ] {
            let got = url_problem(bad).unwrap_or_else(|| panic!("{bad:?} accepted"));
            assert!(
                got.starts_with(&format!("the url {bad:?} is not a bare file name: ")),
                "{got}"
            );
        }
    }

    /// A build is a number and a fingerprint, the shapes the programs' identity writes.
    #[test]
    fn a_build_is_a_number_plus_a_fingerprint() {
        for good in [
            "0.2.5+5e6f7a8b",
            "0.1.0+16706dfe.dirty",
            "0.1.0+unknown",
            "10.20.30+a",
            "1.2.3+0",
        ] {
            assert_eq!(build_problem(good), None, "{good}");
        }
        for (bad, why) in [
            ("0.2.5", "is not <number>+<fingerprint>"),
            ("", "is not <number>+<fingerprint>"),
            ("0.2+abc", "is not a MAJOR.MINOR.PATCH number"),
            ("+abc", "is not a MAJOR.MINOR.PATCH number"),
            ("0.2.5+", "the fingerprint is not"),
            ("0.2.5+ABC", "the fingerprint is not"),
            ("0.2.5+ab_c", "the fingerprint is not"),
            ("0.2.5+ab+c", "the fingerprint is not"),
            ("0.2.5+a b", "the fingerprint is not"),
        ] {
            let got = build_problem(bad).unwrap_or_else(|| panic!("{bad:?} accepted"));
            assert!(got.contains(why), "{bad:?}: {got}");
        }
        assert_eq!(fingerprint_of("0.2.5+5e6f7a8b"), "5e6f7a8b");
        assert_eq!(fingerprint_of("0.2.5"), "");
    }

    #[test]
    fn a_sha256_is_64_hex_digits() {
        let hex = "ab".repeat(32);
        assert_eq!(sha256_from_hex(&hex), Some([0xab; 32]));
        assert_eq!(sha256_from_hex(&hex.to_uppercase()), Some([0xab; 32]));
        assert_eq!(sha256_from_hex(&hex[..62]), None);
        assert_eq!(sha256_from_hex(&format!("{hex}00")), None);
        assert_eq!(sha256_from_hex(&"zz".repeat(32)), None);
    }
}
