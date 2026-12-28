//! `PRINT_SERVICE_BUILD_ID` — which build this is, the gateway's way: the package version plus the
//! short commit of the checkout the crate is built from, `.dirty` when a tracked file differs from
//! that commit, `+unknown` when git or a checkout is not there. The text is put together by the
//! gateway's own file (`prro/src/telemetry/build_id.rs`, std only); asking git is a copy of what
//! `prro/build.rs` does. `PRINT_SERVICE_BUILD_TARGET` — the platform it is built for, as Rust names
//! it. Nothing here can fail the build.

use std::path::{Path, PathBuf};
use std::process::Command;

#[allow(dead_code)]
#[path = "../prro/src/telemetry/build_id.rs"]
mod build_id;

fn main() {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=../prro/src/telemetry/build_id.rs");
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").arg("-C").arg(&dir).args(args).output();
        let out = out.ok().filter(|o| o.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let short = format!("--short={}", build_id::SHORT_HASH_LEN);
    let commit = git(&["rev-parse", &short, "HEAD"]).and_then(|s| build_id::short_hash(&s));
    // Read only: no refresh of the index (that would itself be a change to watch).
    let status = [
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--untracked-files=no",
    ];
    let dirty = commit.is_some() && git(&status).is_some_and(|s| build_id::is_dirty(&s));
    if commit.is_some() {
        for p in watched_git_files(&git, &dir) {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }
    println!(
        "cargo:rustc-env=PRINT_SERVICE_BUILD_ID={}",
        build_id::identity(&version, commit.as_deref(), dirty)
    );
    println!(
        "cargo:rustc-env=PRINT_SERVICE_BUILD_TARGET={}",
        std::env::var("TARGET").unwrap_or_default()
    );
}

/// The git files whose change can change the identity (only those that exist: a missing path would
/// run the script again at every build): HEAD, the packed refs, and the branch HEAD names — when it
/// is packed, the nearest folder that exists, where its loose file appears at the next commit.
fn watched_git_files(git: &dyn Fn(&[&str]) -> Option<String>, dir: &Path) -> Vec<PathBuf> {
    let git_path = |name: &str| -> Option<PathBuf> {
        let p = git(&["rev-parse", "--path-format=absolute", "--git-path", name])
            .or_else(|| git(&["rev-parse", "--git-path", name]))?;
        // An absolute path replaces `dir`.
        Some(dir.join(p))
    };
    let mut out: Vec<PathBuf> = ["HEAD", "packed-refs"]
        .into_iter()
        .filter_map(git_path)
        .filter(|p| p.exists())
        .collect();
    if let Some(p) = git(&["symbolic-ref", "-q", "HEAD"]).and_then(|r| git_path(&r)) {
        out.extend(p.ancestors().find(|p| p.exists()).map(Path::to_path_buf));
    }
    out
}
