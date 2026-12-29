//! The second signature on the gateway's own releases (design
//! `2026-12-19-component-updates.md` §12.2) — **REQUIRED from this build on.**
//!
//! Beside `manifest.json` and its one-line `manifest.json.sig` (by the owner's key, checked
//! as before: any one key of `RELEASE_PUBLIC_KEYS`), a release carries `manifest.json.sig2`, a
//! signature file of one or more lines in the kit's format
//! ([`prro_release_trust::parse_signature_file`]) over the same exact bytes. Once the manifest
//! has been ACCEPTED by that rule, the check fetches the second file, takes the line of `.sig`
//! and the lines of `.sig2` together, and asks the trust root how many DISTINCT keys of it
//! verify ([`judge`]). The answer is one of a small closed set ([`SecondSignature`]), and ONE
//! decision, [`may_install`], asked by every path — the check before anything about the
//! package, the loop, the operator's `install`, the admin page's button — lets a release be
//! downloaded, staged and installed only on [`SecondSignature::Enough`].
//!
//! Anything else — a missing, unreadable or malformed second file, a failed fetch of it, too
//! few keys — is WAITING, not a failed release: nothing is downloaded, the release is not
//! remembered as failed, and the second file is asked again at the next check (the remedy is
//! to publish or fix it for the same manifest; no new version, no restart). Compiled in:
//! nothing in the config, the environment or the admin page turns it off; the only seam is
//! the `test-support` rehearsal root, which replaces the root's keys, never its threshold.

use prro_release_trust::{parse_signature, parse_signature_file, SignatureLine, TrustRoot};

use super::fetch::{SecondSignatureFile, MAX_SECOND_SIGNATURE_BYTES};

/// [`SecondSignature::code`] of a release whose second signature is not published yet.
pub const CODE_MISSING: &str = "SECOND_SIGNATURE_MISSING";
/// …and of one whose second signature could not be fetched.
pub const CODE_UNFETCHABLE: &str = "SECOND_SIGNATURE_UNFETCHABLE";

/// What the second signature showed for a release (module docs); [`may_install`] decides by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecondSignature {
    /// At least `needed` distinct keys of the trust root verify among `.sig` and `.sig2`.
    Enough { keys: usize, needed: usize },
    /// Fewer than `needed`: only `keys` distinct keys of the trust root verify.
    NotEnough { keys: usize, needed: usize },
    /// The source has no `.sig2`.
    Missing,
    /// `.sig2` is not a signature file: why.
    Refused(String),
    /// `.sig2` could not be fetched: why.
    Unfetchable(String),
}

impl SecondSignature {
    /// One word for the audit row: `enough`, `not_enough`, `missing`, `refused`,
    /// `unfetchable`.
    pub fn kind(&self) -> &'static str {
        match self {
            SecondSignature::Enough { .. } => "enough",
            SecondSignature::NotEnough { .. } => "not_enough",
            SecondSignature::Missing => "missing",
            SecondSignature::Refused(_) => "refused",
            SecondSignature::Unfetchable(_) => "unfetchable",
        }
    }

    /// The audit row's `code`: the same answer as [`Self::kind`], as the problem journal reads it
    /// (`problems::decisions` tells a wait from a wrong release by it).
    pub fn code(&self) -> &'static str {
        match self {
            SecondSignature::Enough { .. } => "SECOND_SIGNATURE_ENOUGH",
            SecondSignature::NotEnough { .. } => "SECOND_SIGNATURE_NOT_ENOUGH",
            SecondSignature::Missing => CODE_MISSING,
            SecondSignature::Refused(_) => "SECOND_SIGNATURE_REFUSED",
            SecondSignature::Unfetchable(_) => CODE_UNFETCHABLE,
        }
    }

    /// The result in words, as `status` prints it.
    pub fn in_words(&self) -> String {
        match self {
            SecondSignature::Enough { keys, needed } => {
                format!("enough: {keys} distinct keys of the trust root verify ({needed} needed)")
            }
            SecondSignature::NotEnough { keys, needed } => format!(
                "not enough: {keys} distinct {} of the trust root {} ({needed} needed)",
                if *keys == 1 { "key" } else { "keys" },
                if *keys == 1 { "verifies" } else { "verify" }
            ),
            SecondSignature::Missing => {
                "missing: the update source has no second signature file (.sig2)".to_string()
            }
            SecondSignature::Refused(why) => format!("second signature file refused: {why}"),
            SecondSignature::Unfetchable(why) => {
                format!("second signature file could not be fetched: {why}")
            }
        }
    }

    /// Is the source asked again at the next check? Every answer that does not let the release
    /// be installed: it waits only until its second file is published or fixed for the same
    /// manifest, so an earlier answer is never kept for a later check. "Enough" stands for that
    /// manifest — a fact about its exact bytes and the compiled-in root.
    pub fn asked_again(&self) -> bool {
        may_install(self).is_err()
    }
}

/// May a release whose manifest showed `answer` be installed — its package downloaded and
/// staged, the service stopped for it, installed? Only on [`SecondSignature::Enough`]. The ONE
/// decision every path asks (module docs). `Err` — what the release waits for, in a few words:
/// `missing`, `not enough: 1 of 2`, `refused: <why>`, `not fetched: <why>`.
pub fn may_install(answer: &SecondSignature) -> Result<(), String> {
    match answer {
        SecondSignature::Enough { .. } => Ok(()),
        SecondSignature::NotEnough { keys, needed } => {
            Err(format!("not enough: {keys} of {needed}"))
        }
        SecondSignature::Missing => Err("missing".to_string()),
        SecondSignature::Refused(why) => Err(format!("refused: {why}")),
        SecondSignature::Unfetchable(why) => Err(format!("not fetched: {why}")),
    }
}

/// What the second signature shows for `manifest_bytes`: the line of `.sig` (`signature_text`,
/// already accepted by today's rule) and the lines of the fetched `.sig2`, together, against
/// `root`.
pub fn judge(
    root: &TrustRoot,
    manifest_bytes: &[u8],
    signature_text: &str,
    second: SecondSignatureFile,
) -> SecondSignature {
    let body = match second {
        SecondSignatureFile::Found(body) => body,
        SecondSignatureFile::Missing => return SecondSignature::Missing,
        SecondSignatureFile::TooLarge => {
            return SecondSignature::Refused(format!(
                "larger than {MAX_SECOND_SIGNATURE_BYTES} bytes"
            ))
        }
        SecondSignatureFile::Unfetchable(why) => return SecondSignature::Unfetchable(why),
    };
    let mut lines = match parse_signature_file(&body) {
        Ok(file) => file.lines,
        Err(refusal) => return SecondSignature::Refused(refusal.to_string()),
    };
    // `.sig` keeps its own frozen one-line format (U1's parser).
    if let Ok(first) = parse_signature(signature_text) {
        lines.push(SignatureLine::Ed25519(first));
    }
    let verification = root.verify(manifest_bytes, &lines);
    let (keys, needed) = (verification.distinct_keys(), verification.threshold());
    if verification.is_enough() {
        SecondSignature::Enough { keys, needed }
    } else {
        SecondSignature::NotEnough { keys, needed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::manifest::{generate_key_pair, sign_manifest};

    const MANIFEST: &[u8] = b"{\"schema_version\":1,\"version\":\"0.2.0\"}";

    struct Key {
        pkcs8: Vec<u8>,
        public: [u8; 32],
    }

    fn key() -> Key {
        let (pkcs8, public) = generate_key_pair().unwrap();
        Key { pkcs8, public }
    }

    fn line(k: &Key) -> String {
        sign_manifest(&k.pkcs8, MANIFEST).unwrap()
    }

    fn found(text: &str) -> SecondSignatureFile {
        SecondSignatureFile::Found(text.as_bytes().to_vec())
    }

    /// A rehearsal root {A, B, C} and the three keys.
    fn root() -> (TrustRoot, Key, Key, Key) {
        let (a, b, c) = (key(), key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public, c.public]);
        (root, a, b, c)
    }

    /// A's line in `.sig` and B's in `.sig2`: two distinct keys of the root — enough. (What
    /// "required" will accept.)
    #[test]
    fn a_in_the_first_file_and_b_in_the_second_are_enough() {
        let (root, a, b, c) = root();
        assert_eq!(
            judge(&root, MANIFEST, &line(&a), found(&line(&b))),
            SecondSignature::Enough { keys: 2, needed: 2 }
        );
        // Any two of the three, across the two files; all three are enough too.
        assert_eq!(
            judge(&root, MANIFEST, &line(&b), found(&line(&c))),
            SecondSignature::Enough { keys: 2, needed: 2 }
        );
        assert_eq!(
            judge(&root, MANIFEST, &line(&a), found(&(line(&b) + &line(&c)))),
            SecondSignature::Enough { keys: 3, needed: 2 }
        );
    }

    /// Two keys in the second file alone are enough as well — `.sig` by a key outside the root
    /// (the case A is lost: B and C sign).
    #[test]
    fn two_root_keys_in_the_second_file_are_enough_whatever_the_first() {
        let (root, _a, b, c) = root();
        let stranger = key();
        assert_eq!(
            judge(
                &root,
                MANIFEST,
                &line(&stranger),
                found(&(line(&b) + &line(&c)))
            ),
            SecondSignature::Enough { keys: 2, needed: 2 }
        );
    }

    /// The same key in both files counts once; a key outside the root counts toward nothing;
    /// a line of an unknown algorithm counts toward nothing — "not enough: 1".
    #[test]
    fn the_same_key_twice_a_stranger_or_an_unknown_algorithm_leave_one() {
        let (root, a, _b, _c) = root();
        let stranger = key();
        for second in [
            line(&a),
            line(&stranger),
            "future-alg 00ff\n".to_string(),
            line(&a) + &line(&a) + &line(&stranger) + "future-alg 00ff\n",
        ] {
            assert_eq!(
                judge(&root, MANIFEST, &line(&a), found(&second)),
                SecondSignature::NotEnough { keys: 1, needed: 2 },
                "{second:?}"
            );
        }
    }

    /// The production root (keys A, B and C, two needed) says "not enough" here — none of
    /// these throwaway keys is one of its three, so none counts.
    #[test]
    fn the_production_root_says_not_enough() {
        let (_root, a, b, _c) = root();
        assert_eq!(
            judge(
                &TrustRoot::production(),
                MANIFEST,
                &line(&a),
                found(&line(&b))
            ),
            SecondSignature::NotEnough { keys: 0, needed: 2 }
        );
    }

    /// Missing, too large, malformed, unfetchable: each said as it is.
    #[test]
    fn a_missing_large_malformed_or_unfetchable_file_is_said_as_it_is() {
        let (root, a, _b, _c) = root();
        let first = line(&a);
        assert_eq!(
            judge(&root, MANIFEST, &first, SecondSignatureFile::Missing),
            SecondSignature::Missing
        );
        assert_eq!(
            judge(&root, MANIFEST, &first, SecondSignatureFile::TooLarge),
            SecondSignature::Refused("larger than 65536 bytes".into())
        );
        assert_eq!(
            judge(&root, MANIFEST, &first, found("ed25519 00\n")),
            SecondSignature::Refused(
                "line 1 of the signature file: an `ed25519` signature is 128 hex digits".into()
            )
        );
        assert_eq!(
            judge(&root, MANIFEST, &first, found("")),
            SecondSignature::Refused("the signature file is empty".into())
        );
        assert_eq!(
            judge(
                &root,
                MANIFEST,
                &first,
                SecondSignatureFile::Unfetchable("timed out".into())
            ),
            SecondSignature::Unfetchable("timed out".into())
        );
    }

    /// The words `status` prints, and the audit row's word, for each answer; every answer but
    /// "enough" is asked again at the next check.
    #[test]
    fn each_answer_in_words() {
        for (answer, kind, words, again) in [
            (
                SecondSignature::Enough { keys: 2, needed: 2 },
                "enough",
                "enough: 2 distinct keys of the trust root verify (2 needed)",
                false,
            ),
            (
                SecondSignature::NotEnough { keys: 1, needed: 2 },
                "not_enough",
                "not enough: 1 distinct key of the trust root verifies (2 needed)",
                true,
            ),
            (
                SecondSignature::NotEnough { keys: 0, needed: 2 },
                "not_enough",
                "not enough: 0 distinct keys of the trust root verify (2 needed)",
                true,
            ),
            (
                SecondSignature::Missing,
                "missing",
                "missing: the update source has no second signature file (.sig2)",
                true,
            ),
            (
                SecondSignature::Refused("x".into()),
                "refused",
                "second signature file refused: x",
                true,
            ),
            (
                SecondSignature::Unfetchable("y".into()),
                "unfetchable",
                "second signature file could not be fetched: y",
                true,
            ),
        ] {
            assert_eq!(answer.kind(), kind, "{answer:?}");
            assert_eq!(answer.in_words(), words, "{answer:?}");
            assert_eq!(answer.asked_again(), again, "{answer:?}");
        }
    }

    /// The one decision: only "enough" may be installed; every other answer waits, and says
    /// for what in the few words the status line and the refusals carry.
    #[test]
    fn only_enough_may_be_installed() {
        for (answer, waits) in [
            (SecondSignature::Enough { keys: 2, needed: 2 }, None),
            (SecondSignature::Enough { keys: 3, needed: 2 }, None),
            (
                SecondSignature::NotEnough { keys: 1, needed: 2 },
                Some("not enough: 1 of 2"),
            ),
            (
                SecondSignature::NotEnough { keys: 0, needed: 2 },
                Some("not enough: 0 of 2"),
            ),
            (SecondSignature::Missing, Some("missing")),
            (
                SecondSignature::Refused("larger than 65536 bytes".into()),
                Some("refused: larger than 65536 bytes"),
            ),
            (
                SecondSignature::Unfetchable("timed out".into()),
                Some("not fetched: timed out"),
            ),
        ] {
            assert_eq!(
                may_install(&answer),
                waits.map_or(Ok(()), |w| Err(w.to_string())),
                "{answer:?}"
            );
        }
    }

    /// The gateway's shipped build cannot read the rehearsal root: the trust crate reads
    /// `PRRO_TEST_RELEASE_ROOT` only under its own `test-support`, and this program switches
    /// that on ONLY inside its own `test-support` feature — never as a default, never on the
    /// dependency itself — which an optimised build refuses at compile time (`lib.rs`). (A
    /// source pin: no test of a debug build can watch the compile error fire.)
    #[test]
    fn the_shipped_build_cannot_switch_the_rehearsal_root_on() {
        let manifest = include_str!("../../Cargo.toml");
        let mentions: Vec<&str> = manifest
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#') && l.contains("prro-release-trust"))
            .collect();
        assert_eq!(
            mentions,
            vec![
                "test-support = [\"prro-release-trust/test-support\"]",
                "prro-release-trust = { path = \"../prro-release-trust\" }",
            ],
            "the trust crate is a plain dependency, and its `test-support` rides only with this \
             program's own"
        );
        assert!(
            manifest.lines().any(|l| l.trim() == "default = []"),
            "no default feature (test-support among them)"
        );
        let lib = include_str!("../lib.rs");
        assert!(
            lib.contains(
                "#[cfg(all(feature = \"test-support\", not(debug_assertions)))]\ncompile_error!("
            ),
            "the refusal of `test-support` in an optimised build is gone from lib.rs"
        );
        // The one-key seam beside it is gated the same way.
        let serve = include_str!("serve.rs");
        let read = serve
            .find("std::env::var(\"PRRO_TEST_RELEASE_PUBLIC_KEY\")")
            .expect("the one-key seam reads its variable");
        let gate = serve[..read]
            .rfind("#[cfg(feature = \"test-support\")]")
            .expect("the one-key seam is gated");
        assert!(!serve[gate..read].contains("\n}\n"), "read inside the gate");
    }
}
