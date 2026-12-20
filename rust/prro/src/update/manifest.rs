//! The release manifest and the trust check.
//!
//! A release is two files at the update source: `manifest.json` and `manifest.json.sig`.
//! The signature file is one line, `ed25519 <128 hex digits>`: a detached Ed25519 signature
//! over the manifest's EXACT bytes (no canonicalisation — the bytes that were signed are the
//! bytes that are parsed). It is checked against [`RELEASE_PUBLIC_KEYS`], compiled into the
//! binary; any one of them may have signed (a key is rotated by shipping a release that lists
//! the new key beside the old, signed with the old). The signature is checked BEFORE the JSON
//! is parsed.
//!
//! The manifest (JSON, unknown fields tolerated):
//!
//! ```json
//! { "schema_version": 1, "version": "0.2.0", "urgency": "normal",
//!   "package_url": "prro-0.2.0-x86_64-pc-windows-msvc.exe", "package_size": 31457280,
//!   "package_sha256": "<64 hex>", "min_from_version": "0.1.0",
//!   "issued_at": "2026-12-11T18:00:00Z", "notes": "…", "target": "x86_64-pc-windows-msvc" }
//! ```
//!
//! Refused ([`Refusal`]): no trusted key compiled in, a bad signature, an unreadable or
//! unsupported manifest, another target, a version not STRICTLY newer than the running one
//! (no downgrade, no reinstall), a running version below `min_from_version`, a package address
//! that carries a user name or password, and — for the downloaded package — a size or SHA-256
//! that differs from the manifest's.

use std::path::Path;

use serde::{Deserialize, Serialize};
// Used by the tests below only (`use super::*`); the code that hashed moved with
// `sha256_file`.
#[cfg(test)]
use sha2::{Digest, Sha256};

// The release keys, the signature file and its bare check, the release version, hex, the
// package's SHA-256 and the release tool's signing live in the shared crate (slice K1: one
// trust check for every program that installs a release) and are re-exported at their old
// paths. The manifest, its checks and their order below stay this program's.
pub use prro_release_trust::{
    from_hex, generate_key_pair, public_key_of, sha256_file, sign_manifest, signature_verifies,
    to_hex, Version, RELEASE_PUBLIC_KEYS,
};
// The trust root of the second signature (design §12.2): required beside the rule below
// ([`super::second_signature`]).
pub use prro_release_trust::TrustRoot;
use prro_release_trust::{parse_signature, MalformedSignature, PackageRefusal};

/// The manifest schema this program reads.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// How soon a release goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Urgency {
    /// After every shift has closed (and nothing is in flight).
    Normal,
    /// At the first moment nothing is in flight, open shift or not.
    Urgent,
}

impl Urgency {
    pub fn as_str(self) -> &'static str {
        match self {
            Urgency::Normal => "normal",
            Urgency::Urgent => "urgent",
        }
    }
}

/// The manifest as it is written (unknown fields are ignored).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub version: String,
    pub urgency: Urgency,
    pub package_url: String,
    pub package_size: u64,
    pub package_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_from_version: Option<String>,
    pub issued_at: String,
    #[serde(default)]
    pub notes: String,
    pub target: String,
}

/// A manifest that passed every check: signed by a release key, for this target, newer than
/// the running program and installable from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub version: Version,
    pub urgency: Urgency,
    pub package_url: String,
    pub package_size: u64,
    pub package_sha256: [u8; 32],
    pub min_from_version: Option<Version>,
    pub issued_at: String,
    pub notes: String,
    pub target: String,
}

/// Why a release (or its package) is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("no release key is compiled into this program: self-update is inert")]
    NoTrustedKey,
    #[error("the manifest's signature does not verify with any release key")]
    BadSignature,
    #[error("the signature file is not `ed25519 <128 hex digits>`")]
    MalformedSignature,
    #[error("the manifest cannot be read: {0}")]
    Malformed(String),
    #[error("manifest schema {0} is not supported (this program reads {MANIFEST_SCHEMA_VERSION})")]
    UnsupportedSchema(u32),
    #[error("the package is for {manifest}, this program runs on {running}")]
    WrongTarget { manifest: String, running: String },
    #[error("release {release} is not newer than the running {running}")]
    NotNewer { release: Version, running: Version },
    #[error("release {release} installs only over {min_from} or newer; this is {running}")]
    BelowMinFrom {
        release: Version,
        min_from: Version,
        running: Version,
    },
    #[error("the package has {actual} bytes, the manifest says {expected}")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("the package's SHA-256 differs from the manifest's")]
    HashMismatch,
    #[error(
        "the package address carries a user name or password; an address is logged and \
         shown, so it may hold no secret"
    )]
    CredentialsInPackageUrl,
    #[error("the package cannot be read: {0}")]
    PackageUnreadable(String),
}

/// The shared signature parser's refusal is this program's [`Refusal::MalformedSignature`].
impl From<MalformedSignature> for Refusal {
    fn from(_: MalformedSignature) -> Self {
        Refusal::MalformedSignature
    }
}

/// The shared package check's refusals are this program's of the same names.
impl From<PackageRefusal> for Refusal {
    fn from(refusal: PackageRefusal) -> Self {
        match refusal {
            PackageRefusal::SizeMismatch { expected, actual } => {
                Refusal::SizeMismatch { expected, actual }
            }
            PackageRefusal::HashMismatch => Refusal::HashMismatch,
            PackageRefusal::PackageUnreadable(reason) => Refusal::PackageUnreadable(reason),
        }
    }
}

/// What a manifest is checked against: the release keys, the running version and target —
/// and the trust root the second signature is judged against (design §12.2). Both are required:
/// `keys` ("any one suffices", as before) accepts the manifest, and only then the root, two
/// distinct keys of it, lets the release be installed ([`super::second_signature::may_install`]).
///
/// Production code gets it only from [`Trust::production`]; a test build may inject its own
/// key and pretend another running version ([`Trust::for_test`], `test-support` only).
#[derive(Debug, Clone)]
pub struct Trust {
    keys: Vec<[u8; 32]>,
    running: Version,
    target: String,
    root: TrustRoot,
}

impl Trust {
    /// The keys compiled into this binary, its own version and target; the trust root the
    /// shared crate gives this build ([`prro_release_trust::release_root`]: the compiled-in
    /// root, or in a `test-support` build the rehearsal root `PRRO_TEST_RELEASE_ROOT` names).
    pub fn production() -> Self {
        Self {
            keys: RELEASE_PUBLIC_KEYS.to_vec(),
            running: super::RUNNING_VERSION
                .parse()
                .expect("the crate version is MAJOR.MINOR.PATCH"),
            target: super::BUILD_TARGET.to_string(),
            root: prro_release_trust::release_root(),
        }
    }

    /// TEST SEAM (`test-support` only): other keys, a pretended running version and target
    /// (and the compiled-in trust root; [`Trust::with_root`] gives another).
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(keys: Vec<[u8; 32]>, running: Version, target: &str) -> Self {
        Self {
            keys,
            running,
            target: target.to_string(),
            root: TrustRoot::production(),
        }
    }

    /// TEST SEAM (`test-support` only): another trust root for the second signature — a
    /// rehearsal root of throwaway keys ([`TrustRoot::rehearsal`]: its threshold is the
    /// compiled-in one).
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_root(mut self, root: TrustRoot) -> Self {
        self.root = root;
        self
    }

    /// The trust root the second signature is judged against.
    pub fn root(&self) -> &TrustRoot {
        &self.root
    }

    pub fn running(&self) -> Version {
        self.running
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    /// Is any key compiled in? Without one, every manifest is refused.
    pub fn has_keys(&self) -> bool {
        !self.keys.is_empty()
    }
}

/// Verify a manifest: signature first (over the exact bytes), then content.
pub fn verify_manifest(
    trust: &Trust,
    manifest_bytes: &[u8],
    signature_text: &str,
) -> Result<Release, Refusal> {
    if trust.keys.is_empty() {
        return Err(Refusal::NoTrustedKey);
    }
    parse_signature(signature_text)?;
    let signed_by_a_release_key = trust
        .keys
        .iter()
        .any(|key| signature_verifies(key, manifest_bytes, signature_text));
    if !signed_by_a_release_key {
        return Err(Refusal::BadSignature);
    }
    let m: Manifest =
        serde_json::from_slice(manifest_bytes).map_err(|e| Refusal::Malformed(e.to_string()))?;
    if m.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(Refusal::UnsupportedSchema(m.schema_version));
    }
    if m.target != trust.target {
        return Err(Refusal::WrongTarget {
            manifest: m.target,
            running: trust.target.clone(),
        });
    }
    let version: Version = m.version.parse().map_err(Refusal::Malformed)?;
    if version <= trust.running {
        return Err(Refusal::NotNewer {
            release: version,
            running: trust.running,
        });
    }
    let min_from_version = match &m.min_from_version {
        Some(s) => Some(s.parse::<Version>().map_err(Refusal::Malformed)?),
        None => None,
    };
    if let Some(min_from) = min_from_version {
        if trust.running < min_from {
            return Err(Refusal::BelowMinFrom {
                release: version,
                min_from,
                running: trust.running,
            });
        }
    }
    if chrono::DateTime::parse_from_rfc3339(&m.issued_at).is_err() {
        return Err(Refusal::Malformed(
            "issued_at is not an RFC 3339 time".into(),
        ));
    }
    let package_sha256 = from_hex::<32>(&m.package_sha256)
        .ok_or_else(|| Refusal::Malformed("package_sha256 is not 64 hex digits".into()))?;
    if m.package_size == 0 {
        return Err(Refusal::Malformed("package_size is 0".into()));
    }
    if m.package_url.trim().is_empty() {
        return Err(Refusal::Malformed("package_url is empty".into()));
    }
    if crate::config::carries_credentials(&m.package_url) {
        return Err(Refusal::CredentialsInPackageUrl);
    }
    Ok(Release {
        version,
        urgency: m.urgency,
        package_url: m.package_url,
        package_size: m.package_size,
        package_sha256,
        min_from_version,
        issued_at: m.issued_at,
        notes: m.notes,
        target: m.target,
    })
}

/// Check a downloaded package against its release: size first, then SHA-256 (the shared
/// check, [`prro_release_trust::verify_package`]).
pub fn verify_package(path: &Path, release: &Release) -> Result<(), Refusal> {
    prro_release_trust::verify_package(path, release.package_size, release.package_sha256)
        .map_err(Refusal::from)
}

// ───────────────────────────── the release side ─────────────────────────────

/// What a release says about itself, besides what is read from the package file.
#[derive(Debug, Clone)]
pub struct ReleaseFacts {
    pub version: Version,
    pub urgency: Urgency,
    pub package_url: String,
    pub target: String,
    pub min_from_version: Option<Version>,
    pub notes: String,
    pub issued_at: String,
}

/// A manifest for the package file at `package` (its size and SHA-256 are read from it).
pub fn manifest_for_package(package: &Path, facts: &ReleaseFacts) -> std::io::Result<Manifest> {
    let package_size = std::fs::metadata(package)?.len();
    let package_sha256 = to_hex(&sha256_file(package)?);
    Ok(Manifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        version: facts.version.to_string(),
        urgency: facts.urgency,
        package_url: facts.package_url.clone(),
        package_size,
        package_sha256,
        min_from_version: facts.min_from_version.map(|v| v.to_string()),
        issued_at: facts.issued_at.clone(),
        notes: facts.notes.clone(),
        target: facts.target.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: &str = "x86_64-test-target";

    fn v(s: &str) -> Version {
        s.parse().unwrap()
    }

    struct Fixture {
        pkcs8: Vec<u8>,
        public: [u8; 32],
    }

    fn fixture() -> Fixture {
        let (pkcs8, public) = generate_key_pair().unwrap();
        Fixture { pkcs8, public }
    }

    fn manifest_json(version: &str, target: &str, min_from: Option<&str>) -> Vec<u8> {
        let mut m = serde_json::json!({
            "schema_version": 1,
            "version": version,
            "urgency": "urgent",
            "package_url": "prro-new.exe",
            "package_size": 5,
            "package_sha256": to_hex(&Sha256::digest(b"hello")),
            "issued_at": "2026-12-11T18:00:00Z",
            "notes": "test",
            "target": target,
            "a_field_from_the_future": {"tolerated": true},
        });
        if let Some(min) = min_from {
            m["min_from_version"] = serde_json::json!(min);
        }
        serde_json::to_vec_pretty(&m).unwrap()
    }

    fn trust(f: &Fixture, running: &str) -> Trust {
        Trust::for_test(vec![f.public], v(running), TARGET)
    }

    #[test]
    fn a_signed_manifest_for_this_target_and_a_newer_version_is_accepted() {
        let f = fixture();
        let bytes = manifest_json("0.2.0", TARGET, Some("0.1.0"));
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        let r = verify_manifest(&trust(&f, "0.1.0"), &bytes, &sig).unwrap();
        assert_eq!(r.version, v("0.2.0"));
        assert_eq!(r.urgency, Urgency::Urgent);
        assert_eq!(r.package_size, 5);
        assert_eq!(r.min_from_version, Some(v("0.1.0")));
    }

    #[test]
    fn one_tampered_byte_breaks_the_signature() {
        let f = fixture();
        let bytes = manifest_json("0.2.0", TARGET, None);
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        for i in [0, bytes.len() / 2, bytes.len() - 1] {
            let mut tampered = bytes.clone();
            tampered[i] ^= 0x01;
            assert_eq!(
                verify_manifest(&trust(&f, "0.1.0"), &tampered, &sig),
                Err(Refusal::BadSignature),
                "byte {i}"
            );
        }
        // A tampered signature too.
        let mut bad_sig = sig.clone().into_bytes();
        let last_hex = bad_sig.len() - 2; // before the newline
        bad_sig[last_hex] = if bad_sig[last_hex] == b'0' {
            b'1'
        } else {
            b'0'
        };
        assert_eq!(
            verify_manifest(
                &trust(&f, "0.1.0"),
                &bytes,
                &String::from_utf8(bad_sig).unwrap()
            ),
            Err(Refusal::BadSignature)
        );
    }

    #[test]
    fn a_signature_by_another_key_is_refused_and_any_listed_key_may_sign() {
        let release_key = fixture();
        let stranger = fixture();
        let bytes = manifest_json("0.2.0", TARGET, None);
        let by_stranger = sign_manifest(&stranger.pkcs8, &bytes).unwrap();
        assert_eq!(
            verify_manifest(&trust(&release_key, "0.1.0"), &bytes, &by_stranger),
            Err(Refusal::BadSignature)
        );
        // Rotation: with both keys listed, either signs.
        let both = Trust::for_test(
            vec![release_key.public, stranger.public],
            v("0.1.0"),
            TARGET,
        );
        assert!(verify_manifest(&both, &bytes, &by_stranger).is_ok());
    }

    #[test]
    fn with_no_key_compiled_in_everything_is_refused() {
        let f = fixture();
        let bytes = manifest_json("0.2.0", TARGET, None);
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        let empty = Trust::for_test(vec![], v("0.1.0"), TARGET);
        assert!(!empty.has_keys());
        assert_eq!(
            verify_manifest(&empty, &bytes, &sig),
            Err(Refusal::NoTrustedKey)
        );
        // The production list holds the release key (2026-12-16 on): a manifest signed by
        // another key (the fixture's) is refused for its signature, not for a missing key.
        assert!(!RELEASE_PUBLIC_KEYS.is_empty());
        assert_eq!(
            verify_manifest(&Trust::production(), &bytes, &sig),
            Err(Refusal::BadSignature)
        );
    }

    /// A shipped build trusts a release key: the production trust is not the inert one.
    #[test]
    fn the_production_trust_has_a_release_key() {
        assert!(Trust::production().has_keys());
    }

    /// A manifest that would be installed (this build's target, a newer version) and is
    /// correctly signed — by ANOTHER key, the fixture's — is refused by the production trust
    /// for its signer, and only for its signer: the same bytes and signature pass a trust that
    /// differs from the production one only in its key.
    #[test]
    fn a_manifest_signed_by_another_key_is_refused_by_the_production_trust() {
        let f = fixture();
        let production = Trust::production();
        let newer = Version {
            major: production.running().major + 1,
            minor: 0,
            patch: 0,
        };
        let bytes = manifest_json(&newer.to_string(), production.target(), None);
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        assert_eq!(
            verify_manifest(&production, &bytes, &sig),
            Err(Refusal::BadSignature)
        );
        let same_but_the_fixtures_key =
            Trust::for_test(vec![f.public], production.running(), production.target());
        assert_eq!(
            verify_manifest(&same_but_the_fixtures_key, &bytes, &sig)
                .unwrap()
                .version,
            newer
        );
    }

    /// The production trust accepts no altered or forged signature over an installable
    /// manifest: a signature with one byte flipped, one of all zeros, and the malformed ones.
    #[test]
    fn the_production_trust_accepts_no_altered_or_forged_signature() {
        let f = fixture();
        let production = Trust::production();
        let newer = Version {
            major: production.running().major + 1,
            minor: 0,
            patch: 0,
        };
        let bytes = manifest_json(&newer.to_string(), production.target(), None);
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        let hex = sig.trim().strip_prefix("ed25519 ").unwrap();
        let mut flipped = from_hex::<64>(hex).unwrap();
        flipped[0] ^= 0x01;
        for forged in [
            format!("ed25519 {}\n", to_hex(&flipped)),
            format!("ed25519 {}\n", "0".repeat(128)),
        ] {
            assert_eq!(
                verify_manifest(&production, &bytes, &forged),
                Err(Refusal::BadSignature),
                "{forged:?}"
            );
        }
        for malformed in ["", "ed25519", "ed25519 abcd", "rsa 00"] {
            assert_eq!(
                verify_manifest(&production, &bytes, malformed),
                Err(Refusal::MalformedSignature),
                "{malformed:?}"
            );
        }
    }

    #[test]
    fn a_downgrade_or_the_same_version_is_refused() {
        let f = fixture();
        for (release, running) in [
            ("0.1.0", "0.1.0"),
            ("0.0.9", "0.1.0"),
            ("0.9.9", "1.0.0"),
            ("1.2.2", "1.2.3"),
        ] {
            let bytes = manifest_json(release, TARGET, None);
            let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
            assert_eq!(
                verify_manifest(&trust(&f, running), &bytes, &sig),
                Err(Refusal::NotNewer {
                    release: v(release),
                    running: v(running)
                }),
                "{release} over {running}"
            );
        }
        // Numeric, not lexical: 0.10.0 > 0.9.0.
        let bytes = manifest_json("0.10.0", TARGET, None);
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        assert!(verify_manifest(&trust(&f, "0.9.0"), &bytes, &sig).is_ok());
    }

    #[test]
    fn a_running_version_below_min_from_version_is_refused() {
        let f = fixture();
        let bytes = manifest_json("0.3.0", TARGET, Some("0.2.0"));
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        assert_eq!(
            verify_manifest(&trust(&f, "0.1.5"), &bytes, &sig),
            Err(Refusal::BelowMinFrom {
                release: v("0.3.0"),
                min_from: v("0.2.0"),
                running: v("0.1.5")
            })
        );
        // Exactly the minimum is enough.
        assert!(verify_manifest(&trust(&f, "0.2.0"), &bytes, &sig).is_ok());
    }

    #[test]
    fn another_target_is_refused() {
        let f = fixture();
        let bytes = manifest_json("0.2.0", "aarch64-other", None);
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        assert!(matches!(
            verify_manifest(&trust(&f, "0.1.0"), &bytes, &sig),
            Err(Refusal::WrongTarget { .. })
        ));
    }

    #[test]
    fn malformed_signatures_and_manifests_are_refused() {
        let f = fixture();
        let bytes = manifest_json("0.2.0", TARGET, None);
        for sig in ["", "ed25519", "ed25519 abcd", "rsa 00", "ed25519 zz"] {
            assert_eq!(
                verify_manifest(&trust(&f, "0.1.0"), &bytes, sig),
                Err(Refusal::MalformedSignature),
                "{sig:?}"
            );
        }
        let not_json = b"not json".to_vec();
        let sig = sign_manifest(&f.pkcs8, &not_json).unwrap();
        assert!(matches!(
            verify_manifest(&trust(&f, "0.1.0"), &not_json, &sig),
            Err(Refusal::Malformed(_))
        ));
        let pre_release = manifest_json("0.2.0-rc1", TARGET, None);
        let sig = sign_manifest(&f.pkcs8, &pre_release).unwrap();
        assert!(matches!(
            verify_manifest(&trust(&f, "0.1.0"), &pre_release, &sig),
            Err(Refusal::Malformed(_))
        ));
    }

    #[test]
    fn the_package_must_match_size_and_hash() {
        let f = fixture();
        let bytes = manifest_json("0.2.0", TARGET, None);
        let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
        let release = verify_manifest(&trust(&f, "0.1.0"), &bytes, &sig).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("pkg");
        std::fs::write(&p, b"hello").unwrap();
        assert_eq!(verify_package(&p, &release), Ok(()));
        std::fs::write(&p, b"hellO").unwrap();
        assert_eq!(verify_package(&p, &release), Err(Refusal::HashMismatch));
        std::fs::write(&p, b"hell").unwrap();
        assert_eq!(
            verify_package(&p, &release),
            Err(Refusal::SizeMismatch {
                expected: 5,
                actual: 4
            })
        );
        assert!(matches!(
            verify_package(&dir.path().join("absent"), &release),
            Err(Refusal::PackageUnreadable(_))
        ));
    }

    /// Hex is read in either case: a release whose package hash and signature were written in
    /// capitals (another tool's habit) is the same release, not a malformed one.
    #[test]
    fn hex_in_capitals_is_the_same_hex() {
        assert_eq!(from_hex::<4>("00aB9fFf"), Some([0x00, 0xab, 0x9f, 0xff]));
        assert_eq!(from_hex::<1>("FG"), None);
        let f = fixture();
        let hash = Sha256::digest(b"hello");
        let mut m: serde_json::Value =
            serde_json::from_slice(&manifest_json("0.2.0", TARGET, None)).unwrap();
        m["package_sha256"] = serde_json::json!(to_hex(&hash).to_uppercase());
        let bytes = serde_json::to_vec(&m).unwrap();
        let lower = sign_manifest(&f.pkcs8, &bytes).unwrap();
        let upper = format!(
            "ed25519 {}\n",
            lower
                .trim()
                .strip_prefix("ed25519 ")
                .unwrap()
                .to_uppercase()
        );
        assert_ne!(upper, lower);
        let r = verify_manifest(&trust(&f, "0.1.0"), &bytes, &upper).unwrap();
        assert_eq!(r.package_sha256, <[u8; 32]>::from(hash));
    }

    /// A package address that carries a user name or a password is refused, with a reason of
    /// its own that does not repeat the address. An `@` after the host, or in a bare name
    /// beside the manifest's own address, is not a credential.
    #[test]
    fn a_package_address_with_credentials_is_refused() {
        const SECRET: &str = "PKGPROBE6160";
        let f = fixture();
        let verify = |package_url: &str| {
            let mut m: serde_json::Value =
                serde_json::from_slice(&manifest_json("0.2.0", TARGET, None)).unwrap();
            m["package_url"] = serde_json::json!(package_url);
            let bytes = serde_json::to_vec(&m).unwrap();
            let sig = sign_manifest(&f.pkcs8, &bytes).unwrap();
            verify_manifest(&trust(&f, "0.1.0"), &bytes, &sig)
        };
        for url in [
            format!("https://cdn:{SECRET}@cdn.example/prro.exe"),
            format!("https://{SECRET}@cdn.example/prro.exe"),
        ] {
            let r = verify(&url);
            assert_eq!(r, Err(Refusal::CredentialsInPackageUrl), "{url}");
            assert!(!r.unwrap_err().to_string().contains(SECRET));
        }
        for url in [
            "https://cdn.example/prro.exe",
            "https://cdn.example/rel/a@b.exe",
            "prro-0.2.0.exe",
        ] {
            assert_eq!(verify(url).expect(url).package_url, url);
        }
    }

    /// The urgency is named as the manifest writes it (the status line, the state file, the
    /// audit rows and the admin page show this name).
    #[test]
    fn an_urgency_is_named_as_the_manifest_writes_it() {
        assert_eq!(Urgency::Normal.as_str(), "normal");
        assert_eq!(Urgency::Urgent.as_str(), "urgent");
        for u in [Urgency::Normal, Urgency::Urgent] {
            assert_eq!(
                serde_json::to_value(u).unwrap(),
                serde_json::json!(u.as_str())
            );
        }
    }

    #[test]
    fn the_running_version_and_target_are_the_builds() {
        let t = Trust::production();
        // The version the update compares with is the package's, never a number written down.
        assert_eq!(crate::update::RUNNING_VERSION, env!("CARGO_PKG_VERSION"));
        assert_eq!(t.running().to_string(), crate::update::RUNNING_VERSION);
        assert_eq!(t.target(), crate::update::BUILD_TARGET);
        assert!(!t.target().is_empty());
    }
}
