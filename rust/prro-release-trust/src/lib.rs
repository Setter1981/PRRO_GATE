//! The release trust check and the download, in ONE place for every program that installs a
//! release: the release keys compiled into the binary, the signature file and its check, the
//! release tool's signing, the release version, and the package's size and SHA-256 check.
//!
//! It depends on no program. The gateway (`prro`) re-exports these items at the paths they had
//! before they moved here (`update::manifest`, `update::state`, `config`), so nothing that
//! calls them changed; what a release manifest must say, the order of its checks and the
//! decision to install stay the gateway's.

mod address;
mod files;
mod release;

pub use address::{carries_credentials, shown_address, without_credentials};
pub use files::{sync_dir_of, with_suffix};
pub use release::{
    from_hex, generate_key_pair, parse_signature, public_key_of, sha256_file, sign_manifest,
    signature_verifies, to_hex, verify_package, MalformedSignature, PackageRefusal, Version,
    RELEASE_PUBLIC_KEYS,
};

// `test-support` opens a seam no shipped program may have (plain `http://` to an update
// source). It is never a default feature; this makes an optimised (release) build with it a
// compile error, so it cannot be shipped by accident — the same refusal as `prro`'s.
#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!(
    "the `test-support` feature is for test builds only: it must not be enabled in a release \
     (optimised) build of prro-release-trust"
);
