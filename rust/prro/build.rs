// `sqlx::migrate!()` is a proc-macro that embeds the contents of `migrations/`
// at compile time. Cargo does not, by default, re-run a proc-macro when a file
// inside a watched directory changes, so keep the migration directory watched.
//
// M2/W3 also generates tonic bindings for the production DPS gRPC proto. Use a
// vendored protoc binary so CI and developer machines do not depend on a
// system-level protobuf compiler being installed.

use std::path::{Path, PathBuf};
use std::process::Command;

// The build identity's pieces (std only), shared with the program's own tests.
#[allow(dead_code)]
#[path = "src/telemetry/build_id.rs"]
mod build_id;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=migrations");
    // The secure database's chain, embedded the same way (it was not watched before: a file
    // added there was not seen by an incremental build).
    println!("cargo:rerun-if-changed=migrations_secure");
    // The reverse scripts of both chains (`db::migrations_undo`), embedded the same way.
    println!("cargo:rerun-if-changed=migrations-undo");
    println!("cargo:rerun-if-changed=migrations_secure-undo");
    println!("cargo:rerun-if-changed=proto/fiscal_server.proto");
    // Self-update (`update::manifest`): a release manifest names the target triple its
    // package was built for; the running program compares it with its own.
    if let Ok(target) = std::env::var("TARGET") {
        println!("cargo:rustc-env=PRRO_BUILD_TARGET={target}");
    }
    build_identity();

    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    std::env::set_var("PROTOC", protoc);

    tonic_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(&["proto/fiscal_server.proto"], &["proto"])?;

    main_thread_stack_on_windows();

    Ok(())
}

/// `PRRO_BUILD_ID` — which build this is (`telemetry::build_id`): the package version plus
/// the short commit of the checkout the crate is built from, `.dirty` when a tracked file
/// differs from that commit, `+unknown` when git or a checkout is not there (a source copy).
///
/// Git runs on the HOST (a build script always does — also when cross-compiling with
/// `-Zbuild-std`), as `git -C <this crate's folder>`, so a worktree (whose `.git` is a file
/// naming the real git folder) answers like any checkout. Nothing here can fail the build.
///
/// Re-run when the answer can change: HEAD (a checkout, a detached commit), the branch HEAD
/// names (a commit; its loose file or, when packed, `packed-refs` and the folder a new loose
/// file would appear in), and this crate's `src` (an edit that makes the tree dirty or clean).
/// An edit OUTSIDE `src` that leaves `src` alone is seen at the next re-run only.
fn build_identity() {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    println!("cargo:rerun-if-changed=src");
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let short = format!("--short={}", build_id::SHORT_HASH_LEN);
    let commit = git(&["rev-parse", &short, "HEAD"]).and_then(|s| build_id::short_hash(&s));
    let dirty = commit.is_some()
        && git(&[
            // Read only: no refresh of the index (that would itself be a change to watch).
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=no",
        ])
        .is_some_and(|s| build_id::is_dirty(&s));
    if commit.is_some() {
        for p in watched_git_files(&git, &dir) {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }
    println!(
        "cargo:rustc-env=PRRO_BUILD_ID={}",
        build_id::identity(&version, commit.as_deref(), dirty)
    );
}

/// The git files whose change can change the identity (only those that exist: a missing
/// path would re-run the script on every build).
fn watched_git_files(git: &dyn Fn(&[&str]) -> Option<String>, dir: &Path) -> Vec<PathBuf> {
    let git_path = |name: &str| -> Option<PathBuf> {
        let p = git(&["rev-parse", "--path-format=absolute", "--git-path", name])
            .or_else(|| git(&["rev-parse", "--git-path", name]))?;
        let p = PathBuf::from(p);
        Some(if p.is_absolute() { p } else { dir.join(p) })
    };
    let mut out = Vec::new();
    for name in ["HEAD", "packed-refs"] {
        if let Some(p) = git_path(name).filter(|p| p.exists()) {
            out.push(p);
        }
    }
    // The branch HEAD names; when it is packed, the nearest folder that exists, where its
    // loose file will appear on the next commit.
    if let Some(mut p) = git(&["symbolic-ref", "-q", "HEAD"]).and_then(|r| git_path(&r)) {
        while !p.exists() {
            match p.parent() {
                Some(parent) => p = parent.to_path_buf(),
                None => break,
            }
        }
        if p.exists() {
            out.push(p);
        }
    }
    out
}

/// Give the binaries' main thread on Windows the 8 MiB it has on Linux.
///
/// `main` is `#[tokio::main]`, so the whole top-level future — every subcommand's state
/// machine — is polled on the main thread. Linux gives that thread 8 MiB by default; the
/// Windows linker's default is 1 MiB, and a debug `prro.exe` overflowed it before printing
/// `--help` (first Windows build, 2026-12-06). The reserve is address space, not committed
/// memory.
fn main_thread_stack_on_windows() {
    const STACK_BYTES: u32 = 8 * 1024 * 1024;
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => println!("cargo:rustc-link-arg-bins=/STACK:{STACK_BYTES}"),
        _ => println!("cargo:rustc-link-arg-bins=-Wl,--stack,{STACK_BYTES}"),
    }
}
