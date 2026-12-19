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
mod root;
mod sigfile;

pub use address::{carries_credentials, shown_address, without_credentials};
pub use fetch::{
    available_space, download, download_deadline, get_capped, get_capped_if_present,
    scheme_allowed, FetchError, MaybeBody, FREE_SPACE_MARGIN_BYTES, MANIFEST_DEADLINE,
    PLAIN_HTTP_ALLOWED, READ_TIMEOUT,
};
pub use files::{sync_dir_of, with_suffix};
pub use release::{
    from_hex, generate_key_pair, parse_signature, public_key_of, sha256_file, sign_manifest,
    signature_verifies, to_hex, verify_package, MalformedSignature, PackageRefusal, Version,
    RELEASE_PUBLIC_KEYS,
};
// The signature file of several lines and the trust root — keys and threshold in one object
// (design §9.5, §15): added beside what moved here, without touching it.
#[cfg(any(test, feature = "test-support"))]
pub use root::rehearsal_root_from;
pub use root::{
    fingerprint, release_root, RootVerification, TrustRoot, REHEARSAL_ROOT_ENV, RELEASE_ROOT_KEYS,
    RELEASE_ROOT_THRESHOLD,
};
pub use sigfile::{
    parse_signature_file, SignatureFile, SignatureFileRefusal, SignatureLine, ED25519,
    MAX_SIGNATURE_FILE_BYTES, MAX_SIGNATURE_FILE_LINES,
};

// `test-support` opens a seam no shipped program may have (plain `http://` to an update
// source). It is never a default feature; this makes an optimised (release) build with it a
// compile error, so it cannot be shipped by accident — the same refusal as `prro`'s.
// It also opens the rehearsal trust root (`root::release_root`, `PRRO_TEST_RELEASE_ROOT`).
#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!(
    "the `test-support` feature is for test builds only: it must not be enabled in a release \
     (optimised) build of prro-release-trust"
);

#[cfg(test)]
mod tests {
    /// The test seams (plain `http://`, the rehearsal trust root) cannot be built into an
    /// optimised build: this file keeps the refusal, and the seam reads its variable only under
    /// the feature it refuses. (A source pin: the refusal itself is a compile error, which no
    /// test of a debug build can watch fire.)
    #[test]
    fn the_test_seams_are_refused_in_an_optimised_build() {
        let lib = include_str!("lib.rs");
        assert!(
            lib.contains(
                "#[cfg(all(feature = \"test-support\", not(debug_assertions)))]\ncompile_error!("
            ),
            "the refusal of `test-support` in an optimised build is gone from lib.rs"
        );
        let root = include_str!("root.rs");
        let seam = root
            .find("std::env::var(REHEARSAL_ROOT_ENV)")
            .expect("the seam reads its variable");
        let gate = root[..seam]
            .rfind("#[cfg(feature = \"test-support\")]")
            .expect("the seam is gated");
        assert!(
            !root[gate..seam].contains("\n}\n"),
            "the variable is read inside the `test-support` gate"
        );
        let fetch = include_str!("fetch.rs");
        assert!(fetch.contains(
            "pub const PLAIN_HTTP_ALLOWED: bool = cfg!(any(test, feature = \"test-support\"));"
        ));
    }
}
