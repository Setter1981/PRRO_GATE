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

use std::fmt;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The release public keys (raw Ed25519, 32 bytes each).
///
/// **Empty until the operator generates the release key pair** (`cargo run -p prro --example
/// update_sign -- keygen …` prints the line to put here). While it is empty every manifest is
/// refused ([`Refusal::NoTrustedKey`]): self-update is inert, whatever the config says.
pub const RELEASE_PUBLIC_KEYS: &[[u8; 32]] = &[];

/// The manifest schema this program reads.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// A release version: `MAJOR.MINOR.PATCH`, decimal, nothing else (no pre-release tag).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl FromStr for Version {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let parts: Vec<&str> = s.split('.').collect();
        let number = |p: &str| -> Result<u64, String> {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("{s:?} is not a MAJOR.MINOR.PATCH version"));
            }
            p.parse::<u64>()
                .map_err(|_| format!("{s:?} is not a MAJOR.MINOR.PATCH version"))
        };
        match parts.as_slice() {
            [a, b, c] => Ok(Version {
                major: number(a)?,
                minor: number(b)?,
                patch: number(c)?,
            }),
            _ => Err(format!("{s:?} is not a MAJOR.MINOR.PATCH version")),
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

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

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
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

/// What a manifest is checked against: the release keys, the running version and target.
///
/// Production code gets it only from [`Trust::production`]; a test build may inject its own
/// key and pretend another running version ([`Trust::for_test`], `test-support` only).
#[derive(Debug, Clone)]
pub struct Trust {
    keys: Vec<[u8; 32]>,
    running: Version,
    target: String,
}

impl Trust {
    /// The keys compiled into this binary, its own version and target.
    pub fn production() -> Self {
        Self {
            keys: RELEASE_PUBLIC_KEYS.to_vec(),
            running: super::RUNNING_VERSION
                .parse()
                .expect("the crate version is MAJOR.MINOR.PATCH"),
            target: super::BUILD_TARGET.to_string(),
        }
    }

    /// TEST SEAM (`test-support` only): other keys, a pretended running version and target.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(keys: Vec<[u8; 32]>, running: Version, target: &str) -> Self {
        Self {
            keys,
            running,
            target: target.to_string(),
        }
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

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Decode exactly `N` bytes of hex.
pub fn from_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let b = s.as_bytes();
    if b.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, pair) in b.chunks_exact(2).enumerate() {
        out[i] = (hex_digit(pair[0])? << 4) | hex_digit(pair[1])?;
    }
    Some(out)
}

/// Lower-case hex.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse a signature file: `ed25519 <128 hex>` (surrounding whitespace ignored).
fn parse_signature(text: &str) -> Result<[u8; 64], Refusal> {
    let mut words = text.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some("ed25519"), Some(hex), None) => {
            from_hex::<64>(hex).ok_or(Refusal::MalformedSignature)
        }
        _ => Err(Refusal::MalformedSignature),
    }
}

/// Does the signature file's text verify `bytes` with `public_key`? (The bare signature
/// check — no trust policy; the release tool uses it to check what it just signed.)
pub fn signature_verifies(public_key: &[u8; 32], bytes: &[u8], signature_text: &str) -> bool {
    match parse_signature(signature_text) {
        Ok(signature) => {
            ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
                .verify(bytes, &signature)
                .is_ok()
        }
        Err(_) => false,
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

/// SHA-256 of a file, streamed.
pub fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Check a downloaded package against its release: size first, then SHA-256.
pub fn verify_package(path: &Path, release: &Release) -> Result<(), Refusal> {
    let actual = std::fs::metadata(path)
        .map_err(|e| Refusal::PackageUnreadable(e.to_string()))?
        .len();
    if actual != release.package_size {
        return Err(Refusal::SizeMismatch {
            expected: release.package_size,
            actual,
        });
    }
    let digest = sha256_file(path).map_err(|e| Refusal::PackageUnreadable(e.to_string()))?;
    if digest != release.package_sha256 {
        return Err(Refusal::HashMismatch);
    }
    Ok(())
}

// ───────────────────────────── the release side ─────────────────────────────

/// A fresh Ed25519 key pair: `(PKCS#8 document — the PRIVATE key, public key)`.
pub fn generate_key_pair() -> Result<(Vec<u8>, [u8; 32]), String> {
    use ring::signature::KeyPair;
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| "key generation failed".to_string())?;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| "the generated key does not load".to_string())?;
    let public: [u8; 32] = pair
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| "unexpected public key length".to_string())?;
    Ok((pkcs8.as_ref().to_vec(), public))
}

/// The public key of a PKCS#8 private key.
pub fn public_key_of(pkcs8: &[u8]) -> Result<[u8; 32], String> {
    use ring::signature::KeyPair;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8)
        .map_err(|_| "not an Ed25519 PKCS#8 private key".to_string())?;
    pair.public_key()
        .as_ref()
        .try_into()
        .map_err(|_| "unexpected public key length".to_string())
}

/// The signature file's text for `manifest_bytes`, signed with a PKCS#8 private key.
pub fn sign_manifest(pkcs8: &[u8], manifest_bytes: &[u8]) -> Result<String, String> {
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8)
        .map_err(|_| "not an Ed25519 PKCS#8 private key".to_string())?;
    Ok(format!(
        "ed25519 {}\n",
        to_hex(pair.sign(manifest_bytes).as_ref())
    ))
}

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
        // The production list is empty in this slice: the feature is inert.
        assert!(RELEASE_PUBLIC_KEYS.is_empty());
        assert_eq!(
            verify_manifest(&Trust::production(), &bytes, &sig),
            Err(Refusal::NoTrustedKey)
        );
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

    #[test]
    fn versions_parse_strictly() {
        assert_eq!(v("1.20.3").to_string(), "1.20.3");
        for bad in ["1.2", "1.2.3.4", "a.b.c", "1.2.-3", "", "1..3", "+1.2.3"] {
            assert!(bad.parse::<Version>().is_err(), "{bad:?}");
        }
        assert!(v("1.0.0") > v("0.99.99"));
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

    /// The release tool checks what it just signed with the public key of the private key it
    /// signed with: that key must be the pair's own.
    #[test]
    fn the_public_key_of_a_private_key_is_its_own() {
        let a = fixture();
        let b = fixture();
        assert_ne!(a.public, b.public);
        assert_eq!(public_key_of(&a.pkcs8), Ok(a.public));
        assert_eq!(public_key_of(&b.pkcs8), Ok(b.public));
        assert!(public_key_of(b"not a private key").is_err());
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
        assert_eq!(t.running().to_string(), crate::update::RUNNING_VERSION);
        assert_eq!(t.target(), crate::update::BUILD_TARGET);
        assert!(!t.target().is_empty());
    }
}
