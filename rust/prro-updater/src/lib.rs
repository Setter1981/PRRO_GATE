//! The update service, `prro-updater` (design
//! `docs/superpowers/specs/2026-12-19-component-updates.md`): one small program per PC that
//! will keep every program of a site's kit up to date. It knows nothing about registers or
//! fiscal matters and depends on the shared trust crate (`prro-release-trust`), never on the
//! gateway.
//!
//! **This build is slice K2: it looks and touches no program.** It reads a signed kit manifest
//! ([`kit`]) — the signatures over the exact bytes first, two distinct keys of the trust root
//! (the shared root's threshold; there is no build that accepts one) — compares the serial
//! with this PC's floors ([`serial`]), keeps the local records of where each program is
//! installed ([`record`]) and compares the installed files' SHA-256 with what the kit lists
//! ([`plan`]); `prro-updater status | register | forget | list` ([`cli`]). The release tool
//! writes and signs kit manifests with the same parser ([`release`]).
//!
//! What it writes, exactly: record files in its own state folder, by `register` and `forget`.
//! It replaces, stops and starts no program, installs nothing and fetches nothing.
//!
//! **Slice K3a** adds the seam of the system's job scheduler ([`scheduler`]: Windows' by its
//! own tools, "not supported on this platform yet" elsewhere) and `prro-updater probe
//! scheduler` ([`probe`]), which proves the scheduler on the PC it runs on — one job of its
//! own registered, run, read back and removed again, with its files. Nothing else of K3 (no
//! service, no judge, no probation, no fetch).

pub mod cli;
pub mod config;
pub mod json;
pub mod kit;
pub mod names;
pub mod plan;
pub mod platform;
pub mod probe;
pub mod record;
pub mod release;
pub mod scheduler;
pub mod serial;

// `test-support` opens the shared crate's rehearsal trust root (throwaway keys). It is never a
// default feature; this makes an optimised (release) build with it a compile error, so it cannot
// be shipped by accident — the same refusal as the shared crate's and `prro`'s.
#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!(
    "the `test-support` feature is for test builds only: it must not be enabled in a release \
     (optimised) build of prro-updater"
);

#[cfg(test)]
mod tests {
    /// The test seam cannot be built into an optimised build: this file keeps the refusal. (A
    /// source pin: the refusal itself is a compile error, which no test of a debug build can
    /// watch fire.)
    #[test]
    fn the_test_seam_is_refused_in_an_optimised_build() {
        let lib = include_str!("lib.rs");
        assert!(lib.contains(
            "#[cfg(all(feature = \"test-support\", not(debug_assertions)))]\ncompile_error!("
        ));
    }

    /// The threshold is the shared root's — compiled in, two distinct keys. The production
    /// root holds one key today, so no real kit is accepted yet: the honest answer until the
    /// other keys exist.
    #[test]
    fn the_threshold_is_the_shared_roots_two_distinct_keys() {
        assert_eq!(prro_release_trust::RELEASE_ROOT_THRESHOLD, 2);
        assert_eq!(prro_release_trust::TrustRoot::production().threshold(), 2);
    }
}
