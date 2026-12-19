//! The build's identity, embedded at compile time as `PRRO_BUILD_IDENTITY`:
//!
//! * `<package version>+<commit>` — the commit as the first 8 hex digits of `git rev-parse
//!   HEAD`, e.g. `0.1.0+16706dfe`;
//! * `.dirty` after it when a tracked file differs from that commit (or git cannot say that
//!   none does): `0.1.0+16706dfe.dirty`;
//! * `<package version>+unknown` when git cannot say which commit — no git on the build host,
//!   or the sources are not a git checkout (this package's `Cargo.toml` is not tracked by the
//!   repository git finds).
//!
//! and the target triple as `PRRO_BUILD_TARGET` (for `--version`).
//!
//! The format is shared by every site tool: this file is copied AS IT IS into
//! windows/maria304-tap, windows/maria304-mirror and windows/webcheck-import, and
//! windows/webcheck-tee/BuildIdentity.targets does the same for the C# tee. Keep them identical.
//!
//! Plain std, no network. A build script runs on the build host, also when cross-compiling
//! (`--target`, `-Zbuild-std`). Works in a git worktree (`.git` is a file there) and with a
//! detached HEAD. It runs again when the commit can have changed (HEAD, its branch, the packed
//! refs, the index, HEAD's log), or the package's own files or a path dependency's change.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let version = std::env::var("CARGO_PKG_VERSION").expect("set by cargo");
    let target = std::env::var("TARGET").expect("set by cargo");
    let mut watched = package_files(&dir);
    let commit = commit(&dir, &mut watched);
    // A path that does not exist would make cargo run this script at every build.
    for path in watched.iter().filter(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!(
        "cargo:rustc-env=PRRO_BUILD_IDENTITY={version}+{}",
        commit.as_deref().unwrap_or("unknown")
    );
    println!("cargo:rustc-env=PRRO_BUILD_TARGET={target}");
}

/// The package's own files, and those of its path dependencies (`path = "…"` in Cargo.toml):
/// an edit there can make the tree dirty.
fn package_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = ["build.rs", "Cargo.toml", "Cargo.lock", "src"]
        .iter()
        .map(|name| dir.join(name))
        .collect();
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
    for line in manifest.lines() {
        let Some((_, after)) = line.split_once("path = \"") else {
            continue;
        };
        let Some((path, _)) = after.split_once('"') else {
            continue;
        };
        files.push(dir.join(path).join("Cargo.toml"));
        files.push(dir.join(path).join("src"));
    }
    files
}

/// `git <args>` run in `dir`: its output, trimmed, when it succeeds.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        // Never take a lock or rewrite the index (`status` would refresh it otherwise).
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// `<8 hex digits>` or `<8 hex digits>.dirty`; `None` when git cannot say which commit.
fn commit(dir: &Path, watched: &mut Vec<PathBuf>) -> Option<String> {
    // These sources must be what the repository git finds tracks: a copy of them that merely
    // sits inside some other checkout is not that checkout.
    git(dir, &["ls-files", "--error-unmatch", "Cargo.toml"])?;
    let head = git(dir, &["rev-parse", "HEAD"])?.to_ascii_lowercase();
    if head.len() < 40 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if let Some(git_dir) = git(dir, &["rev-parse", "--absolute-git-dir"]) {
        watch_head(Path::new(&git_dir), watched);
    }
    // Untracked files are not counted (as `git describe --dirty`); a status that fails cannot
    // vouch for a clean tree.
    let dirty = git(dir, &["status", "--porcelain", "--untracked-files=no"])
        .is_none_or(|changes| !changes.is_empty());
    Some(format!(
        "{}{}",
        &head[..8],
        if dirty { ".dirty" } else { "" }
    ))
}

/// The files that change when the commit does. A worktree keeps its HEAD, index and logs in a
/// git folder of its own and shares the refs with the main repository (`commondir`, relative to
/// the worktree's git folder).
fn watch_head(git_dir: &Path, watched: &mut Vec<PathBuf>) {
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .map_or_else(|_| git_dir.to_path_buf(), |text| git_dir.join(text.trim()));
    watched.push(git_dir.join("HEAD"));
    watched.push(git_dir.join("index"));
    watched.push(git_dir.join("logs").join("HEAD"));
    watched.push(common.join("packed-refs"));
    if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD")) {
        if let Some(reference) = head.trim().strip_prefix("ref: ") {
            watched.push(common.join(reference));
        }
    }
}
