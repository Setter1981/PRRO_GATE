// `sqlx::migrate!()` is a proc-macro that embeds the contents of `migrations/`
// at compile time. Cargo does not, by default, re-run a proc-macro when a file
// inside a watched directory changes, so keep the migration directory watched.
//
// M2/W3 also generates tonic bindings for the production DPS gRPC proto. Use a
// vendored protoc binary so CI and developer machines do not depend on a
// system-level protobuf compiler being installed.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=migrations_archive");
    println!("cargo:rerun-if-changed=proto/fiscal_server.proto");
    // Self-update (`update::manifest`): a release manifest names the target triple its
    // package was built for; the running program compares it with its own.
    if let Ok(target) = std::env::var("TARGET") {
        println!("cargo:rustc-env=PRRO_BUILD_TARGET={target}");
    }

    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    std::env::set_var("PROTOC", protoc);

    tonic_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(&["proto/fiscal_server.proto"], &["proto"])?;

    main_thread_stack_on_windows();

    Ok(())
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
