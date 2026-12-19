//! The build's identity, for `--version` and the heartbeat's `version`
//! (`<package version>+<build>`, `src/build_info.rs`): the git commit the program is built from —
//! its short hash, `.dirty` appended when the package's files differ from it — and the target
//! triple. Plain std, no network: git is asked if it is there; when it is not, or the source is
//! not a checkout, the build is `unknown`. (The old-Windows build cross-compiles with
//! `-Zbuild-std`: this script runs on the host there.)

use std::path::Path;
use std::process::Command;

fn main() {
    let package = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_owned());
    let git = |args: &[&str]| -> Option<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(&package)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let commit = git(&["rev-parse", "--short=8", "HEAD"])
        .filter(|hash| !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()));
    let build = match commit {
        None => "unknown".to_owned(),
        // Tracked changes, or new files, in the package itself.
        Some(hash) => match git(&["status", "--porcelain", "--", "."]) {
            Some(changes) if changes.is_empty() => hash,
            _ => format!("{hash}.dirty"),
        },
    };
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_owned());
    println!("cargo:rustc-env=PRRO_MIRROR_BUILD={build}");
    println!("cargo:rustc-env=PRRO_MIRROR_TARGET={target}");

    // Built again when the package's files or git's idea of HEAD change. Only paths that exist:
    // a missing one would have the script run on every build.
    for path in [
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
        "src",
        "tests",
        "README.md",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let mut watched = vec![
        "HEAD".to_owned(),
        "index".to_owned(),
        "packed-refs".to_owned(),
    ];
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watched.push(reference);
    }
    for name in watched {
        if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
            let path = Path::new(&package).join(path);
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}
