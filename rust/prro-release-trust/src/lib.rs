//! The release trust check and the download, in ONE place for every program that installs a
//! release: the release keys compiled into the binary, the signature file and its check, the
//! release tool's signing, the release version, the package's size and SHA-256 check, the HTTP
//! agent (no redirects, a timeout on every read), the capped reads, the scheme rule and the
//! resumable, verified download.
//!
//! It depends on no program. The gateway (`prro`) re-exports these items at the paths they had
//! before they moved here (`update::manifest`, `update::fetch`, `update::state`, `config`), so
//! nothing that calls them changed; what a release manifest must say, the order of its checks
//! and the decision to install stay the gateway's.

mod address;
mod fetch;
mod files;
mod release;

pub use address::{carries_credentials, shown_address, without_credentials};
pub use fetch::{
    available_space, download, download_deadline, get_capped, scheme_allowed, FetchError,
    FREE_SPACE_MARGIN_BYTES, MANIFEST_DEADLINE, PLAIN_HTTP_ALLOWED, READ_TIMEOUT,
};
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
