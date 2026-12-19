//! `prro-updater` — the update service. This build only looks (slice K2) and can prove this
//! PC's job scheduler (slice K3a, `probe scheduler`): see the library's `cli` module for the
//! commands and what they write.

fn main() {
    let mut out = Vec::new();
    let result = prro_updater::cli::run(
        std::env::args_os(),
        &prro_updater::cli::Env::real(),
        &mut out,
    );
    for line in &out {
        println!("{line}");
    }
    if let Err(failure) = result {
        eprintln!("{}", failure.message);
        std::process::exit(failure.code);
    }
}
