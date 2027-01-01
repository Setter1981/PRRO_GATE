//! The licence root keys: whose delegations are believed.
//!
//! Not the release keys (`prro-release-trust`): a key that may sign a release must not be able to
//! sign a licence, nor the other way round.

/// The licence root public keys (raw Ed25519), compiled in. ANY ONE of them suffices.
///
/// EMPTY: the owner makes his key later, and its PUBLIC half is added here by a reviewed change.
/// An empty list verifies nothing ([`crate::Refusal::NoRootKey`]).
pub const LICENCE_ROOT_KEYS: &[[u8; 32]] = &[];

/// TEST SEAM (`test-support` builds only): the environment variable that names rehearsal roots —
/// public keys, 64 hex digits each, separated by commas.
pub const REHEARSAL_ROOTS_ENV: &str = "PRRO_TEST_LICENCE_ROOTS";

/// The roots this program believes: the compiled-in ones — or, in a `test-support` build only,
/// the ones [`REHEARSAL_ROOTS_ENV`] names when it names them correctly (any malformed entry: the
/// compiled-in ones, so the seam fails closed).
pub fn licence_roots() -> Vec<[u8; 32]> {
    #[cfg(feature = "test-support")]
    if let Some(roots) = std::env::var(REHEARSAL_ROOTS_ENV)
        .ok()
        .as_deref()
        .and_then(rehearsal_roots_from)
    {
        return roots;
    }
    LICENCE_ROOT_KEYS.to_vec()
}

/// TEST SEAM: the roots a value of [`REHEARSAL_ROOTS_ENV`] names; `None` when any entry is not
/// 64 hex digits.
#[cfg(any(test, feature = "test-support"))]
pub fn rehearsal_roots_from(value: &str) -> Option<Vec<[u8; 32]>> {
    value
        .split(',')
        .map(|key| prro_release_trust::from_hex::<32>(key.trim()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use prro_release_trust::{generate_key_pair, to_hex, RELEASE_PUBLIC_KEYS, RELEASE_ROOT_KEYS};

    /// The list as it is meant to be today. Whoever adds the owner's key edits this test too.
    #[test]
    fn no_root_key_is_compiled_in_yet_and_never_a_release_key() {
        assert_eq!(LICENCE_ROOT_KEYS.len(), 0);
        for key in LICENCE_ROOT_KEYS {
            assert!(!RELEASE_PUBLIC_KEYS.contains(key) && !RELEASE_ROOT_KEYS.contains(key));
        }
    }

    #[test]
    fn the_seams_value_is_comma_separated_public_keys() {
        let (a, b) = (
            generate_key_pair().unwrap().1,
            generate_key_pair().unwrap().1,
        );
        let value = format!("{}, {}", to_hex(&a), to_hex(&b));
        assert_eq!(rehearsal_roots_from(&value), Some(vec![a, b]));
        for bad in [String::new(), format!("{value},"), "zz".repeat(32)] {
            assert_eq!(rehearsal_roots_from(&bad), None, "{bad:?}");
        }
    }

    /// The only test that touches the variable.
    #[cfg(feature = "test-support")]
    #[test]
    fn the_seam_replaces_the_roots_only_when_it_is_well_formed() {
        let a = generate_key_pair().unwrap().1;
        std::env::set_var(REHEARSAL_ROOTS_ENV, to_hex(&a));
        let named = licence_roots();
        std::env::set_var(REHEARSAL_ROOTS_ENV, "not a key");
        let malformed = licence_roots();
        std::env::remove_var(REHEARSAL_ROOTS_ENV);
        assert_eq!(named, vec![a]);
        assert_eq!(malformed, LICENCE_ROOT_KEYS.to_vec());
        assert_eq!(licence_roots(), LICENCE_ROOT_KEYS.to_vec());
    }

    #[cfg(not(feature = "test-support"))]
    #[test]
    fn without_the_seam_the_roots_are_the_compiled_in_ones() {
        assert_eq!(licence_roots(), LICENCE_ROOT_KEYS.to_vec());
    }
}
