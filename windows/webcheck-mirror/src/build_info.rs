//! Which build is running (`build.rs`): `--version` prints it, the heartbeat's `version` carries
//! it — a field the gateway forwards to the collector as it is (cut at 64 characters).

/// `<package version>+<short git hash>`, `.dirty` appended when the package's files differed
/// from that commit; `<package version>+unknown` when built without git or outside a checkout.
/// E.g. `0.1.0+9ae4cc5e`, `0.1.0+9ae4cc5e.dirty`, `0.1.0+unknown`.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("PRRO_MIRROR_BUILD"));

/// The target triple it was built for (`x86_64-pc-windows-gnu`, `i686-win7-windows-gnu`, …).
pub const TARGET: &str = env!("PRRO_MIRROR_TARGET");
