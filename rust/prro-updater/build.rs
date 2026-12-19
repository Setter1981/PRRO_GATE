// The target triple this build is for: a record's default variant, the update service's own
// variant in a kit manifest (design `2026-12-19-component-updates.md` §3.4, §4.3), `--version`.
//
// On every Windows target the program carries the application manifest `app.manifest`, which
// declares only `requestedExecutionLevel level="asInvoker"`. Do not remove it: Windows' installer
// detection (UAC, since Vista) treats a 32-bit program with no such declaration whose file name
// contains "install", "setup", "update" or "patch" as an installer and demands elevation, so
// `prro-updater.exe status` from an ordinary user's prompt never runs (seen 2026-12-19 on the
// i686-win7-windows-gnu build: the same file under another name ran). Any other 32-bit program
// of ours with one of those four words in its name needs the same.
use std::path::Path;

/// The application manifest, relative to this package (tests/cli.rs reads the same file).
const MANIFEST: &str = "app.manifest";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={MANIFEST}");
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=PRRO_UPDATER_TARGET={target}");
    // `embed-manifest` writes the manifest as a resource object linked into the binaries (gnu
    // targets) or hands it to LINK.EXE (`/MANIFEST:EMBED`, msvc). It reaches the `prro-updater`
    // binary only (`cargo:rustc-link-arg-bins`; also that binary's own unit-test build), not the
    // examples, the library's tests or tests/. A Windows target it does not know fails the build
    // rather than ship a program without the manifest.
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
        embed_manifest::embed_manifest_file(Path::new(&dir).join(MANIFEST))
            .unwrap_or_else(|e| panic!("embedding {MANIFEST} for {target}: {e}"));
    }
}
