//! Which build is running: `--version` and the heartbeat say the same thing —
//! `<package version>+<short git hash>[.dirty]` (or `+unknown`), and the target triple.

use std::process::Command;

use prro_webcheck_mirror::build_info::{TARGET, VERSION};
use prro_webcheck_mirror::heartbeat::Heartbeat;

const BIN: &str = env!("CARGO_BIN_EXE_prro-webcheck-mirror");

/// `<package version>+9ae4cc5e`, `…+9ae4cc5e.dirty` or `…+unknown`.
fn is_build_identity(version: &str) -> bool {
    let Some(build) = version.strip_prefix(concat!(env!("CARGO_PKG_VERSION"), "+")) else {
        return false;
    };
    let hash = build.strip_suffix(".dirty").unwrap_or(build);
    build == "unknown" || (hash.len() >= 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[test]
fn the_build_identity_has_its_shape() {
    assert!(is_build_identity(VERSION), "{VERSION}");
    assert!(
        VERSION.len() <= 64,
        "the gateway cuts `version` at 64: {VERSION}"
    );
    // Relative to the package version, so a version bump changes nothing here.
    let v = env!("CARGO_PKG_VERSION");
    for good in [
        format!("{v}+9ae4cc5e"),
        format!("{v}+9ae4cc5e.dirty"),
        format!("{v}+unknown"),
    ] {
        assert!(is_build_identity(&good), "{good}");
    }
    for bad in [
        v.to_owned(),
        format!("{v}+"),
        format!("{v}+zz"),
        format!("{v}+9ae4cc5e-dirty"),
        // Another version's build (a `1` put before the package version).
        format!("1{v}+9ae4cc5e"),
    ] {
        assert!(!is_build_identity(&bad), "{bad}");
    }
    assert!(TARGET.split('-').count() >= 3, "{TARGET}");
}

#[test]
fn version_prints_the_build_and_the_target() {
    for flag in ["--version", "-V"] {
        let output = Command::new(BIN).arg(flag).output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{flag}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("prro-webcheck-mirror {VERSION} {TARGET}\n"),
            "{flag}"
        );
        assert!(output.stderr.is_empty(), "{flag}");
    }
    // Not an option of a command.
    let output = Command::new(BIN).args(["--version", "x"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn the_heartbeat_carries_the_build_in_its_version_and_the_target_in_its_host() {
    let dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(dir.path()).unwrap();
    heartbeat.write().unwrap();
    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(heartbeat.path()).unwrap()).unwrap();
    assert_eq!(file["version"], VERSION);
    assert_eq!(file["host"]["target"], TARGET);
}

#[test]
fn the_build_is_the_commit_the_package_is_checked_out_at() {
    let asked = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output();
    let Ok(output) = asked else {
        // No git here: nothing to compare with (the build says `unknown`, checked above).
        return;
    };
    if !output.status.success() {
        assert!(VERSION.ends_with("+unknown"), "not a checkout: {VERSION}");
        return;
    }
    let head = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(
        VERSION.starts_with(&format!("{}+{head}", env!("CARGO_PKG_VERSION"))),
        "{VERSION}, checked out at {head}"
    );
}
