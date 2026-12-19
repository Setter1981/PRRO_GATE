//! The trust root: the release keys TOGETHER WITH their threshold, in one object (design
//! `2026-12-19-component-updates.md` §9.5, §12.2).
//!
//! It answers one question only — which DISTINCT keys of the root verify among these
//! signature lines over these exact bytes, and is that at least the threshold
//! ([`TrustRoot::verify`] → [`RootVerification::is_enough`]). It has no "does any one key
//! verify": a key of the root alone never suffices. The same key verifying two lines counts
//! once (by the key's bytes, even if the root were to list it twice); a line that verifies
//! with no key of the root counts toward nothing; a line of an algorithm the reader does not
//! know never reaches it ([`crate::parse_signature_file`] ignores it).
//!
//! This is NOT [`crate::RELEASE_PUBLIC_KEYS`]: that list means "any one listed key suffices"
//! and stays the owner's key alone, for U1's existing check, unchanged. The build server's key
//! and the spare go into [`RELEASE_ROOT_KEYS`] only — appended there by a reviewed change —
//! never into that list, where either would by itself install a gateway.
//!
//! A test build may take a rehearsal root of throwaway keys ([`release_root`], the
//! `test-support` seam `PRRO_TEST_RELEASE_ROOT`). The seam replaces the KEYS, never the
//! threshold: no constructor takes a threshold, and no build — test or not — accepts on fewer
//! than [`RELEASE_ROOT_THRESHOLD`] distinct keys.

use crate::sigfile::SignatureLine;

/// How many distinct keys of the root must verify. Compiled in; nothing at run time and no
/// test seam changes it.
pub const RELEASE_ROOT_THRESHOLD: usize = 2;

// No build accepts a release on one key through the root (design §9.5: K = 2).
const _: () = assert!(
    RELEASE_ROOT_THRESHOLD >= 2,
    "the trust root never accepts on fewer than two distinct keys"
);

/// The keys of the production trust root (raw Ed25519 public keys).
///
/// Three keys, all different, in this order (each as `update_sign -- keygen` / `pubkey`
/// printed it):
///
/// - key A — the owner's release key, the same key as in [`crate::RELEASE_PUBLIC_KEYS`] (hex
///   `49de7e5f30f45e5637bbb9332af13708e435447d6026219eedba358192381e01`);
/// - key B — the second signature's key (hex
///   `b9c1aca56f5f091a38cf8e64f3e000534144cc50b55648fb1166c156c53d4be6`);
/// - key C — the spare (hex
///   `7456353f3033e07fa2ae92847006e614a0d7b20f568595151dd0304241cf3812`).
///
/// With [`RELEASE_ROOT_THRESHOLD`] = 2, any two of the three make a release acceptable to the
/// root; no one of them does. `RELEASE_PUBLIC_KEYS` itself is unchanged — key A alone — and B
/// and C never go there. A key is added, replaced or retired here by a reviewed change only.
pub const RELEASE_ROOT_KEYS: &[[u8; 32]] = &[
    [
        0x49, 0xde, 0x7e, 0x5f, 0x30, 0xf4, 0x5e, 0x56, 0x37, 0xbb, 0xb9, 0x33, 0x2a, 0xf1, 0x37,
        0x08, 0xe4, 0x35, 0x44, 0x7d, 0x60, 0x26, 0x21, 0x9e, 0xed, 0xba, 0x35, 0x81, 0x92, 0x38,
        0x1e, 0x01,
    ],
    [
        0xb9, 0xc1, 0xac, 0xa5, 0x6f, 0x5f, 0x09, 0x1a, 0x38, 0xcf, 0x8e, 0x64, 0xf3, 0xe0, 0x00,
        0x53, 0x41, 0x44, 0xcc, 0x50, 0xb5, 0x56, 0x48, 0xfb, 0x11, 0x66, 0xc1, 0x56, 0xc5, 0x3d,
        0x4b, 0xe6,
    ],
    [
        0x74, 0x56, 0x35, 0x3f, 0x30, 0x33, 0xe0, 0x7f, 0xa2, 0xae, 0x92, 0x84, 0x70, 0x06, 0xe6,
        0x14, 0xa0, 0xd7, 0xb2, 0x0f, 0x56, 0x85, 0x95, 0x15, 0x1d, 0xd0, 0x30, 0x42, 0x41, 0xcf,
        0x38, 0x12,
    ],
];

/// TEST SEAM (`test-support` builds only): the environment variable that names a rehearsal
/// root — public keys, 64 hex digits each, separated by commas. Read by [`release_root`], the
/// one function the release tool and the gateway both ask.
pub const REHEARSAL_ROOT_ENV: &str = "PRRO_TEST_RELEASE_ROOT";

/// Keys and their threshold (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustRoot {
    keys: Vec<[u8; 32]>,
    threshold: usize,
    rehearsal: bool,
}

impl TrustRoot {
    /// The root compiled into this build: [`RELEASE_ROOT_KEYS`], [`RELEASE_ROOT_THRESHOLD`].
    pub fn production() -> Self {
        Self {
            keys: RELEASE_ROOT_KEYS.to_vec(),
            threshold: RELEASE_ROOT_THRESHOLD,
            rehearsal: false,
        }
    }

    /// TEST SEAM (`test-support` only): a rehearsal root of other keys — with the SAME
    /// compiled-in threshold. There is no way to give it another one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rehearsal(keys: Vec<[u8; 32]>) -> Self {
        Self {
            keys,
            threshold: RELEASE_ROOT_THRESHOLD,
            rehearsal: true,
        }
    }

    /// The root's public keys (to name them; they are not secret).
    pub fn keys(&self) -> &[[u8; 32]] {
        &self.keys
    }

    /// How many distinct keys must verify.
    pub fn threshold(&self) -> usize {
        self.threshold
    }

    /// Is this a rehearsal root (the test seam), not the compiled-in one?
    pub fn is_rehearsal(&self) -> bool {
        self.rehearsal
    }

    /// Which DISTINCT keys of this root verify among `lines` over exactly `bytes`.
    pub fn verify(&self, bytes: &[u8], lines: &[SignatureLine]) -> RootVerification {
        let mut verified: Vec<[u8; 32]> = Vec::new();
        for key in &self.keys {
            // A key counts once, however many lines it made (or times the root lists it).
            if verified.contains(key) {
                continue;
            }
            if lines.iter().any(|line| line.verifies(key, bytes)) {
                verified.push(*key);
            }
        }
        RootVerification {
            verified,
            threshold: self.threshold,
        }
    }
}

/// What the root found ([`TrustRoot::verify`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootVerification {
    verified: Vec<[u8; 32]>,
    threshold: usize,
}

impl RootVerification {
    /// The distinct keys of the root that verify, in the root's order (to name them).
    pub fn verified_keys(&self) -> &[[u8; 32]] {
        &self.verified
    }

    /// How many distinct keys of the root verify (to report it; acceptance is
    /// [`Self::is_enough`]).
    pub fn distinct_keys(&self) -> usize {
        self.verified.len()
    }

    /// How many are needed.
    pub fn threshold(&self) -> usize {
        self.threshold
    }

    /// At least the threshold of distinct keys of the root verify — the root's one answer.
    pub fn is_enough(&self) -> bool {
        self.verified.len() >= self.threshold
    }
}

/// The trust root this program checks against: the compiled-in one — or, in a `test-support`
/// build only, the rehearsal root [`REHEARSAL_ROOT_ENV`] names when it names one correctly
/// (any entry that is not 64 hex digits: the compiled-in root, which accepts nothing a
/// rehearsal key signed — the seam fails closed).
pub fn release_root() -> TrustRoot {
    #[cfg(feature = "test-support")]
    if let Some(root) = std::env::var(REHEARSAL_ROOT_ENV)
        .ok()
        .as_deref()
        .and_then(rehearsal_root_from)
    {
        return root;
    }
    TrustRoot::production()
}

/// TEST SEAM (`test-support` only): the rehearsal root a value of [`REHEARSAL_ROOT_ENV`]
/// names — public keys, 64 hex digits each, separated by commas (white space around each
/// allowed); `None` when any entry is not.
#[cfg(any(test, feature = "test-support"))]
pub fn rehearsal_root_from(value: &str) -> Option<TrustRoot> {
    value
        .split(',')
        .map(|key| crate::release::from_hex::<32>(key.trim()))
        .collect::<Option<Vec<_>>>()
        .map(TrustRoot::rehearsal)
}

/// A key's short name: the first 16 hex digits of its public key — the digits `update_sign`'s
/// `keygen` and `pubkey` print first. A name to tell the root's few keys apart in a report,
/// never a check (the check uses the whole key).
pub fn fingerprint(public_key: &[u8; 32]) -> String {
    crate::release::to_hex(&public_key[..8])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::{from_hex, generate_key_pair, sign_manifest, to_hex, RELEASE_PUBLIC_KEYS};
    use crate::sigfile::parse_signature_file;

    const MANIFEST: &[u8] = b"{\"schema_version\":1,\"version\":\"9.9.9\"}";

    struct Key {
        pkcs8: Vec<u8>,
        public: [u8; 32],
    }

    fn key() -> Key {
        let (pkcs8, public) = generate_key_pair().unwrap();
        Key { pkcs8, public }
    }

    /// `key`'s signature line over `bytes`.
    fn line_by(key: &Key, bytes: &[u8]) -> SignatureLine {
        let text = sign_manifest(&key.pkcs8, bytes).unwrap();
        parse_signature_file(text.as_bytes()).unwrap().lines[0]
    }

    fn lines_by(keys: &[&Key]) -> Vec<SignatureLine> {
        keys.iter().map(|k| line_by(k, MANIFEST)).collect()
    }

    /// A rehearsal root of three throwaway keys, and the keys.
    fn three() -> (TrustRoot, Key, Key, Key) {
        let (a, b, c) = (key(), key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public, c.public]);
        (root, a, b, c)
    }

    /// "Two": any two distinct keys of the root are enough — A + B, A + C, B + C — and the
    /// report names exactly them, in the root's order.
    #[test]
    fn two_distinct_keys_of_the_root_are_enough() {
        let (root, a, b, c) = three();
        for (pair, named) in [
            ([&a, &b], [a.public, b.public]),
            ([&a, &c], [a.public, c.public]),
            ([&c, &b], [b.public, c.public]),
        ] {
            let v = root.verify(MANIFEST, &lines_by(&pair));
            assert!(v.is_enough(), "{v:?}");
            assert_eq!(v.distinct_keys(), 2);
            assert_eq!(v.verified_keys(), &named);
            assert_eq!(v.threshold(), 2);
        }
    }

    /// Three of three is enough too (at least the threshold, not exactly it).
    #[test]
    fn three_distinct_keys_of_the_root_are_enough() {
        let (root, a, b, c) = three();
        let v = root.verify(MANIFEST, &lines_by(&[&a, &b, &c]));
        assert!(v.is_enough(), "{v:?}");
        assert_eq!(v.distinct_keys(), 3);
    }

    /// One key of the root alone is refused — whichever key — and so are no lines at all.
    #[test]
    fn one_key_of_the_root_alone_is_not_enough() {
        let (root, a, b, c) = three();
        for k in [&a, &b, &c] {
            let v = root.verify(MANIFEST, &lines_by(&[k]));
            assert!(!v.is_enough(), "{v:?}");
            assert_eq!(v.verified_keys(), &[k.public]);
        }
        let none = root.verify(MANIFEST, &[]);
        assert!(!none.is_enough());
        assert_eq!(none.distinct_keys(), 0);
    }

    /// "Distinct": the same key twice — two lines by one key (Ed25519 signs deterministically,
    /// so the second line is the same line) — counts once and is refused; so is a root that
    /// lists one key twice.
    #[test]
    fn the_same_key_twice_counts_once() {
        let (root, a, _b, _c) = three();
        let v = root.verify(MANIFEST, &lines_by(&[&a, &a, &a]));
        assert_eq!(v.distinct_keys(), 1);
        assert!(!v.is_enough(), "{v:?}");
        let listed_twice = TrustRoot::rehearsal(vec![a.public, a.public]);
        let v = listed_twice.verify(MANIFEST, &lines_by(&[&a]));
        assert_eq!(v.verified_keys(), &[a.public]);
        assert!(!v.is_enough(), "{v:?}");
    }

    /// "The root's keys only": a line by a key outside the root counts toward nothing — one
    /// root key plus any number of strangers is still one.
    #[test]
    fn a_key_outside_the_root_counts_toward_nothing() {
        let (root, a, _b, _c) = three();
        let (s1, s2) = (key(), key());
        let v = root.verify(MANIFEST, &lines_by(&[&a, &s1, &s2]));
        assert_eq!(v.verified_keys(), &[a.public]);
        assert!(!v.is_enough(), "{v:?}");
        let v = root.verify(MANIFEST, &lines_by(&[&s1, &s2]));
        assert_eq!(v.distinct_keys(), 0);
    }

    /// The exact bytes: lines over other bytes verify nothing, even by the root's keys.
    #[test]
    fn lines_over_other_bytes_verify_nothing() {
        let (root, a, b, _c) = three();
        let other = b"{\"schema_version\":1,\"version\":\"9.9.8\"}";
        let lines = vec![line_by(&a, other), line_by(&b, other)];
        assert!(root.verify(other, &lines).is_enough());
        let v = root.verify(MANIFEST, &lines);
        assert_eq!(v.distinct_keys(), 0);
    }

    /// The production root: keys A, B and C, exactly these bytes in this order, and the
    /// threshold 2. Key A is the same bytes as `RELEASE_PUBLIC_KEYS`' one key, and that list is
    /// still key A alone — B and C are in the root only. No signature by a key outside the
    /// root moves it. (No test holds a private half of these keys: that two of them are
    /// enough is the rehearsal-root tests' subject — the same code, other keys.)
    #[test]
    fn the_production_root_is_keys_a_b_and_c_and_needs_two_of_them() {
        let root = TrustRoot::production();
        assert!(!root.is_rehearsal());
        assert_eq!(root.threshold(), 2);
        assert_eq!(root.keys(), RELEASE_ROOT_KEYS);
        assert_eq!(
            root.keys()
                .iter()
                .map(|k| to_hex(k.as_slice()))
                .collect::<Vec<_>>(),
            vec![
                "49de7e5f30f45e5637bbb9332af13708e435447d6026219eedba358192381e01".to_string(),
                "b9c1aca56f5f091a38cf8e64f3e000534144cc50b55648fb1166c156c53d4be6".to_string(),
                "7456353f3033e07fa2ae92847006e614a0d7b20f568595151dd0304241cf3812".to_string(),
            ]
        );
        assert_eq!(
            RELEASE_PUBLIC_KEYS.len(),
            1,
            "the old rule's list stays the owner's key alone"
        );
        assert_eq!(&root.keys()[..1], RELEASE_PUBLIC_KEYS);
        for other in &root.keys()[1..] {
            assert!(
                !RELEASE_PUBLIC_KEYS.contains(other),
                "B and C never go into the any-one-key list"
            );
        }
        let (s1, s2, s3) = (key(), key(), key());
        let v = root.verify(MANIFEST, &lines_by(&[&s1, &s2, &s3]));
        assert_eq!(v.distinct_keys(), 0);
        assert!(!v.is_enough());
    }

    /// The production root's keys are pairwise different (the review rule for adding B and C).
    #[test]
    fn the_production_roots_keys_are_all_different() {
        for (i, k) in RELEASE_ROOT_KEYS.iter().enumerate() {
            assert!(
                !RELEASE_ROOT_KEYS[..i].contains(k),
                "key {i} is listed twice"
            );
        }
    }

    /// The seam replaces the keys and never the threshold: a rehearsal root of one, two, three
    /// or more keys needs two distinct of them, like the production root.
    #[test]
    fn a_rehearsal_root_cannot_lower_the_threshold() {
        let keys: Vec<Key> = (0..4).map(|_| key()).collect();
        for n in 1..=4 {
            let root = TrustRoot::rehearsal(keys[..n].iter().map(|k| k.public).collect());
            assert!(root.is_rehearsal());
            assert_eq!(root.threshold(), RELEASE_ROOT_THRESHOLD);
            let v = root.verify(MANIFEST, &lines_by(&[&keys[0]]));
            assert!(!v.is_enough(), "{n} keys: one signed");
        }
    }

    /// The seam's value: comma-separated 64-hex public keys, white space around each allowed;
    /// any entry that is not 64 hex digits (or an empty value) names no root.
    #[test]
    fn the_seams_value_is_comma_separated_public_keys() {
        let (a, b, c) = (key(), key(), key());
        let value = format!(
            "{}, {} ,{}",
            to_hex(&a.public),
            to_hex(&b.public).to_uppercase(),
            to_hex(&c.public)
        );
        let root = rehearsal_root_from(&value).expect("three keys");
        assert_eq!(root.keys(), &[a.public, b.public, c.public]);
        assert_eq!(root.threshold(), RELEASE_ROOT_THRESHOLD);
        assert!(root.is_rehearsal());
        for bad in [
            String::new(),
            format!("{},", to_hex(&a.public)),
            format!("{} {}", to_hex(&a.public), to_hex(&b.public)),
            format!("{}0", to_hex(&a.public)),
            "zz".repeat(32),
        ] {
            assert_eq!(rehearsal_root_from(&bad), None, "{bad:?}");
        }
        assert_eq!(
            rehearsal_root_from(&to_hex(&a.public)).map(|r| r.keys().to_vec()),
            Some(vec![a.public])
        );
    }

    /// In a `test-support` build, `release_root` takes the seam's root when the variable names
    /// one, and the compiled-in root when it is absent or malformed (fails closed). (The only
    /// test that touches the variable.)
    #[cfg(feature = "test-support")]
    #[test]
    fn release_root_takes_the_seams_root_only_when_it_is_well_formed() {
        let (a, b) = (key(), key());
        let value = format!("{},{}", to_hex(&a.public), to_hex(&b.public));
        std::env::set_var(REHEARSAL_ROOT_ENV, &value);
        let seamed = release_root();
        std::env::set_var(REHEARSAL_ROOT_ENV, "not a key");
        let malformed = release_root();
        std::env::remove_var(REHEARSAL_ROOT_ENV);
        let absent = release_root();
        assert_eq!(seamed, TrustRoot::rehearsal(vec![a.public, b.public]));
        assert_eq!(seamed.threshold(), 2);
        assert_eq!(malformed, TrustRoot::production());
        assert_eq!(absent, TrustRoot::production());
    }

    /// A build without the seam reads no variable: the compiled-in root, always.
    #[cfg(not(feature = "test-support"))]
    #[test]
    fn without_the_seam_release_root_is_the_compiled_in_root() {
        assert_eq!(release_root(), TrustRoot::production());
    }

    /// A fingerprint is the first 16 hex digits of the public key.
    #[test]
    fn a_fingerprint_is_the_first_16_hex_digits_of_the_public_key() {
        let k = from_hex::<32>("49de7e5f30f45e5637bbb9332af13708e435447d6026219eedba358192381e01")
            .unwrap();
        assert_eq!(fingerprint(&k), "49de7e5f30f45e56");
        let a = key();
        assert_eq!(fingerprint(&a.public), to_hex(&a.public)[..16]);
    }
}
