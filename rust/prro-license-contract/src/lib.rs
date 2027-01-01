//! # The licence contract
//!
//! What the gateway and the licensing server (`prro-license-server`) agree on.
//!
//! * **The licence** ([`Licence`]) is a JSON text. It is kept and carried as the EXACT text that
//!   was signed: a reader verifies the bytes first and parses them second, and nobody ever
//!   serialises a licence again.
//! * **Two keys.** The ROOT key is the owner's and stays offline. It signs a [`Delegation`]: "this
//!   ISSUING key may issue licences from … to …". The issuing key lives on the server and signs
//!   the licences. What travels is the whole chain, [`SignedLicence`].
//! * **[`verify`]** is the one function that says whether a licence is genuine; every refusal is a
//!   named [`Refusal`]. Whether a genuine licence is in force now is another question
//!   ([`in_force`]): a lapsed licence is not a forged one. Whose licence it is — that it names
//!   THIS register — is the reader's own look at [`Licence::fiscal_number`].
//! * **The check** ([`CheckRequest`] → [`CheckAnswer`], `POST` [`CHECK_PATH`]). Requests are
//!   strict: an unknown field is refused. Answers and the signed texts are open: unknown fields
//!   are ignored and every enum has a catch-all, so the two sides may be of different versions.
//!
//! Every time is UTC, RFC 3339, whole seconds, ending in `Z`.

mod check;
mod licence;
mod roots;
mod utc;

pub use check::{
    is_fiscal_number, reason, AttachmentState, CheckAnswer, CheckRegister, CheckRequest,
    DealerAnswer, ErrorAnswer, RegisterAnswer, RegisterState, CHECK_PATH, CHECK_SCHEMA,
    FISCAL_NUMBER_DIGITS, MAX_BODY_BYTES, MAX_REGISTERS,
};
pub use licence::{
    in_force, verify, verify_delegation, Delegation, Licence, LicenceKind, Refusal, SignedLicence,
    DELEGATION_SCHEMA, LICENCE_SCHEMA, PURPOSE_LICENCE,
};
#[cfg(any(test, feature = "test-support"))]
pub use roots::rehearsal_roots_from;
pub use roots::{licence_roots, LICENCE_ROOT_KEYS, REHEARSAL_ROOTS_ENV};

// The rehearsal roots may never be in a shipped program (the same refusal as
// `prro-release-trust`'s).
#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!(
    "the `test-support` feature is for test builds only: it must not be enabled in a release \
     (optimised) build of prro-license-contract"
);

#[cfg(test)]
mod tests {
    /// A source pin: the refusal is a compile error, which no test of a debug build can watch.
    #[test]
    fn the_test_seam_is_refused_in_an_optimised_build() {
        assert!(include_str!("lib.rs").contains(
            "#[cfg(all(feature = \"test-support\", not(debug_assertions)))]\ncompile_error!("
        ));
        let roots = include_str!("roots.rs");
        let read = roots.find("std::env::var(REHEARSAL_ROOTS_ENV)").unwrap();
        let gate = roots[..read]
            .rfind("#[cfg(feature = \"test-support\")]")
            .expect("the seam is gated");
        assert!(!roots[gate..read].contains("\n}\n"));
    }
}
