//! Which build this is (`build.rs`): `<package version>+<8 hex digits of the commit>`,
//! `.dirty` after it, or `+unknown` — the format every site tool shares — in `--version` and
//! the heartbeat.

use std::path::Path;
use std::process::Command;

use maria304_mirror::{BUILD_IDENTITY, BUILD_TARGET};

/// `git <args>` in this package's folder, when git is there and succeeds.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")))
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[test]
fn the_identity_is_the_package_version_and_the_commit() {
    let identity = BUILD_IDENTITY;
    let after = identity
        .strip_prefix(concat!(env!("CARGO_PKG_VERSION"), "+"))
        .unwrap_or_else(|| panic!("{identity}: not <package version>+…"));
    let commit = after.strip_suffix(".dirty").unwrap_or(after);
    let hex8 = commit.len() == 8
        && commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    assert!(after == "unknown" || hex8, "{identity}");
    assert!(identity.len() <= 64, "the heartbeat keeps 64 characters");
    // Built (just now, by this `cargo test`) from a git checkout: the commit is HEAD's.
    if git(&["ls-files", "--error-unmatch", "Cargo.toml"]).is_some() {
        if let Some(head) = git(&["rev-parse", "HEAD"]) {
            assert_eq!(commit, &head[..8], "{identity}");
        }
    }
}

#[test]
fn version_prints_the_identity_and_the_target() {
    let output = Command::new(env!("CARGO_BIN_EXE_maria304-mirror"))
        .arg("--version")
        .output()
        .expect("run maria304-mirror");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("maria304-mirror {BUILD_IDENTITY} ({BUILD_TARGET})\n")
    );
    assert!(
        BUILD_TARGET.contains('-'),
        "a target triple: {BUILD_TARGET}"
    );
}
