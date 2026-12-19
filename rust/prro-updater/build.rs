// The target triple this build is for: a record's default variant, the update service's own
// variant in a kit manifest (design `2026-12-19-component-updates.md` §3.4, §4.3), `--version`.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=PRRO_UPDATER_TARGET={target}");
}
