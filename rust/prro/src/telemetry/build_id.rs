//! Which build a program is — `<package version>+<short git commit>`, `.dirty` appended when
//! the source tree had uncommitted changes, `+unknown` when there was no git checkout (or no
//! git) to ask: `0.1.0+16706dfe`, `0.1.0+16706dfe.dirty`, `0.1.0+unknown`.
//!
//! Fixed at compile time: the gateway's `build.rs` asks git and includes THIS file (std only,
//! no crate paths) to put the answer together; the program reads it as
//! [`super::BUILD`]. The identity is what telemetry sends as `build`, beside the bare package
//! `version` that the self-updater, the collector's version order and "fixed in" compare —
//! those never see the commit.

/// The commit length the identity carries.
pub const SHORT_HASH_LEN: usize = 8;

/// `git rev-parse --short=8 HEAD`'s answer as a commit token: 4 to 40 hex digits (lower
/// case), else nothing.
pub fn short_hash(git_output: &str) -> Option<String> {
    let h = git_output.trim();
    ((4..=40).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| h.to_ascii_lowercase())
}

/// Whether `git status --porcelain` printed anything (a tracked file differs from the commit).
pub fn is_dirty(porcelain: &str) -> bool {
    !porcelain.trim().is_empty()
}

/// The build identity of `version` at `commit` (`None` — unknown).
pub fn identity(version: &str, commit: Option<&str>, dirty: bool) -> String {
    match commit {
        Some(c) if dirty => format!("{version}+{c}.dirty"),
        Some(c) => format!("{version}+{c}"),
        None => format!("{version}+unknown"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_is_version_plus_commit_dirty_or_unknown() {
        assert_eq!(identity("0.1.0", Some("16706dfe"), false), "0.1.0+16706dfe");
        assert_eq!(
            identity("0.1.0", Some("16706dfe"), true),
            "0.1.0+16706dfe.dirty"
        );
        assert_eq!(identity("0.1.0", None, false), "0.1.0+unknown");
        assert_eq!(identity("0.2.1", None, true), "0.2.1+unknown");
    }

    #[test]
    fn only_a_hex_commit_of_4_to_40_digits_is_taken() {
        assert_eq!(short_hash("16706dfe\n").as_deref(), Some("16706dfe"));
        assert_eq!(short_hash(" ABCD ").as_deref(), Some("abcd"));
        assert_eq!(
            short_hash(&"a".repeat(40)).as_deref(),
            Some(&*"a".repeat(40))
        );
        let too_long = "a".repeat(41);
        for bad in [
            "",
            "abc",
            "16706dfz",
            "fatal: not a git repository",
            too_long.as_str(),
        ] {
            assert_eq!(short_hash(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_tree_is_dirty_when_status_lists_a_file() {
        assert!(is_dirty(" M rust/prro/src/main.rs\n"));
        assert!(!is_dirty(""));
        assert!(!is_dirty("\n"));
    }
}
