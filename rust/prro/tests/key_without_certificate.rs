//! A key file whose container carries no certificate (Key-6.dat, a PFX with only the key bag):
//! the certificate comes from the `.cer` beside the key, or — once — from the CA, and is
//! accepted only if it is that key's.
//!
//! `prro::crypto::key_file` is what every key load goes through; these tests pin its rules.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use prro::crypto::key_file::{
    certificate_path, fetch_certificate, fetch_certificate_if_missing, open, with_certificate_file,
    CertificateSource, FetchCertificateError, KeyFileError, OpenedKey,
};
use prro::crypto::{
    CertDer, CryptoError, CryptoProvider, DstuVerifyResult, FetchKind, SignCmsRequest,
    SignedCmsBytes, SigningSession,
};
use prro_crypto::core::point::compress_point;
use prro_crypto::interop::prro::containers::{ContainerError, ContainerFormat, ExtractedKey};
use prro_crypto::{Curve, FieldEl, Point};

/// A real signing certificate (KeyUsage digitalSignature) — of some other key.
const SOMEBODY_ELSES_SIGNING_CERT: &[u8] =
    include_bytes!("../../prro_crypto/tests/fixtures/SELF_SIGNED1.cer");
/// A real key-agreement certificate (no digitalSignature) — of yet another key.
const SOMEBODY_ELSES_AGREEMENT_CERT: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

/// A key-only container, as Key-6.dat yields it.
fn key_only() -> ExtractedKey {
    let mut d = [0u8; 32];
    for (i, byte) in d.iter_mut().enumerate() {
        *byte = 0x11 + u8::try_from(i).unwrap();
    }
    d[31] = 0x01; // well below the curve order
    ExtractedKey {
        format: ContainerFormat::Key6Dat,
        param_d: zeroize::Zeroizing::new(d),
        certs: Vec::new(),
    }
}

/// The key's public key the textbook way, `Q = −d·G` — independent of the constant-time
/// arithmetic the code under test uses.
fn public_key(key: &ExtractedKey) -> Vec<u8> {
    let curve = Curve::dstu_pb_257();
    let d = FieldEl::from_le_bytes(&key.param_d[..], curve.mod_words);
    let g = Point::new(curve.base_x.clone(), curve.base_y.clone());
    compress_point(&g.mul(&d, &curve).negate(), &curve)
}

/// `template` re-issued, as it were, to `key`: the same certificate with its 33 public-key
/// bytes replaced. The CA signature no longer verifies — nothing here looks at it — while the
/// parts that ARE looked at (subjectPublicKeyInfo, KeyUsage) are those of a real certificate.
fn certificate_for(key: &ExtractedKey, template: &[u8]) -> Vec<u8> {
    let mut cert = template.to_vec();
    let theirs = prro_crypto::cms::envelope::extract_cert_pubkey_bytes(&cert).unwrap();
    let ours = public_key(key);
    let at = cert
        .windows(theirs.len())
        .position(|w| w == theirs.as_slice())
        .expect("public key bytes inside the certificate");
    cert[at..at + ours.len()].copy_from_slice(&ours);
    cert
}

fn own_certificate(key: &ExtractedKey) -> Vec<u8> {
    certificate_for(key, SOMEBODY_ELSES_SIGNING_CERT)
}

fn ski_of(cert: &[u8]) -> [u8; 32] {
    prro_crypto::cms::envelope::compute_ski(
        &prro_crypto::cms::envelope::extract_cert_pubkey_bytes(cert).unwrap(),
    )
}

struct Dir(tempfile::TempDir);

impl Dir {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn key(&self) -> PathBuf {
        self.0.path().join("cashier.pfx")
    }
    fn cer(&self) -> PathBuf {
        self.0.path().join("cashier.cer")
    }
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.0.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

// ── where the certificate file lives ─────────────────────────────────────────────────────────

#[test]
fn the_certificate_file_is_beside_the_key_with_the_same_name_and_the_cer_extension() {
    assert_eq!(
        certificate_path(Path::new("/keys/cashier.pfx")),
        Some(PathBuf::from("/keys/cashier.cer"))
    );
    assert_eq!(
        certificate_path(Path::new("/keys/Key-6.dat")),
        Some(PathBuf::from("/keys/Key-6.cer"))
    );
    assert_eq!(
        certificate_path(Path::new("/keys/cashier")),
        Some(PathBuf::from("/keys/cashier.cer"))
    );
    assert_eq!(
        certificate_path(Path::new("Бондарук.pfx")),
        Some(PathBuf::from("Бондарук.cer"))
    );
    // A key that is itself named `.cer` has no such file: it would be the key.
    assert_eq!(certificate_path(Path::new("/keys/Key40A0.cer")), None);
}

// ── opening a key file ───────────────────────────────────────────────────────────────────────

#[test]
fn a_key_only_container_without_a_certificate_file_opens_and_says_where_one_is_expected() {
    let dir = Dir::new();

    let opened = with_certificate_file(key_only(), &dir.key()).unwrap();

    assert_eq!(
        opened.certificate,
        CertificateSource::Missing {
            expected: dir.cer()
        }
    );
    assert!(opened.key.certs.is_empty());
    assert!(opened.key.signing_cert().is_none());
}

#[test]
fn a_key_only_container_takes_its_own_certificate_from_the_file_beside_it() {
    let dir = Dir::new();
    let own = own_certificate(&key_only());
    std::fs::write(dir.cer(), &own).unwrap();

    let opened = with_certificate_file(key_only(), &dir.key()).unwrap();

    assert_eq!(opened.certificate, CertificateSource::File(dir.cer()));
    assert_eq!(opened.key.signing_cert(), Some(own.as_slice()));
}

#[test]
fn somebody_elses_certificate_beside_the_key_is_an_error_not_a_key_without_certificate() {
    let dir = Dir::new();
    std::fs::write(dir.cer(), SOMEBODY_ELSES_SIGNING_CERT).unwrap();

    let err = with_certificate_file(key_only(), &dir.key())
        .err()
        .expect("refused");

    match err {
        KeyFileError::CertificateFileRefused { path, reason } => {
            assert_eq!(path, dir.cer());
            assert!(
                matches!(reason, ContainerError::CertificateNotForThisKey),
                "{reason:?}"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_certificate_file_that_is_not_a_certificate_is_an_error() {
    let dir = Dir::new();
    std::fs::write(dir.cer(), b"-----BEGIN CERTIFICATE-----\nnot DER\n").unwrap();

    let err = with_certificate_file(key_only(), &dir.key())
        .err()
        .expect("refused");

    assert!(
        matches!(
            &err,
            KeyFileError::CertificateFileRefused {
                reason: ContainerError::CertificateUnreadable(_),
                ..
            }
        ),
        "{err:?}"
    );
    // The message names the file and carries no key material.
    assert!(err.to_string().contains("cashier.cer"), "{err}");
}

#[test]
fn a_certificate_file_that_exists_but_cannot_be_read_is_an_error() {
    let dir = Dir::new();
    // A directory where the file should be: present, not readable as a file.
    std::fs::create_dir(dir.cer()).unwrap();

    let err = with_certificate_file(key_only(), &dir.key())
        .err()
        .expect("refused");

    assert!(
        matches!(err, KeyFileError::CertificateFileUnreadable { ref path, .. } if *path == dir.cer()),
        "{err:?}"
    );
}

#[test]
fn a_container_that_carries_its_certificates_never_looks_at_the_file_beside_it() {
    let dir = Dir::new();
    // The file beside the key is somebody else's — it would be refused if it were read.
    std::fs::write(dir.cer(), SOMEBODY_ELSES_AGREEMENT_CERT).unwrap();
    let mut key = key_only();
    key.format = ContainerFormat::Jks;
    key.certs = vec![SOMEBODY_ELSES_SIGNING_CERT.to_vec()];

    let opened = with_certificate_file(key, &dir.key()).unwrap();

    assert_eq!(opened.certificate, CertificateSource::Container);
    assert_eq!(opened.key.certs, vec![SOMEBODY_ELSES_SIGNING_CERT.to_vec()]);
}

#[test]
fn a_file_that_is_not_a_key_container_fails_as_the_container_not_as_a_missing_certificate() {
    let dir = Dir::new();
    std::fs::write(dir.cer(), own_certificate(&key_only())).unwrap();

    let err = open(&dir.key(), b"this is not a key container", "password")
        .err()
        .expect("refused");

    assert!(matches!(err, KeyFileError::Container(_)), "{err:?}");
}

// ── fetching the certificate from the CA ─────────────────────────────────────────────────────

/// A CA that knows certificates by key identifier.
struct Ca {
    known: Vec<([u8; 32], Vec<u8>)>,
    asked: Mutex<Vec<(Vec<String>, [u8; 32])>>,
}

impl Ca {
    fn knowing(certs: &[(&[u8; 32], &[u8])]) -> Self {
        Self {
            known: certs
                .iter()
                .map(|(ski, cert)| (**ski, cert.to_vec()))
                .collect(),
            asked: Mutex::new(Vec::new()),
        }
    }
    fn asked(&self) -> Vec<(Vec<String>, [u8; 32])> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl CryptoProvider for Ca {
    async fn sign_cms_detached(
        &self,
        _: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        unimplemented!("a certificate fetch does not sign")
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unimplemented!("a certificate fetch does not verify")
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unimplemented!("a certificate fetch does not decrypt")
    }
    async fn fetch_cert_by_ski(
        &self,
        urls: &[String],
        ski: &[u8; 32],
        _timeout: Duration,
    ) -> Result<CertDer, CryptoError> {
        self.asked.lock().unwrap().push((urls.to_vec(), *ski));
        self.known
            .iter()
            .find(|(known, _)| known == ski)
            .map(|(_, cert)| CertDer(cert.clone()))
            .ok_or(CryptoError::CertFetch {
                reason: FetchKind::AllUrlsFailed,
            })
    }
}

fn urls() -> Vec<String> {
    vec![
        "http://ca.one.example/services/cmp/".to_owned(),
        "http://ca.two.example/services/cmp/".to_owned(),
    ]
}

const TIMEOUT: Duration = Duration::from_secs(1);

#[tokio::test]
async fn the_certificate_is_fetched_by_the_keys_identifier_checked_and_saved_beside_the_key() {
    let dir = Dir::new();
    let mut key = key_only();
    let own = own_certificate(&key);
    let ca = Ca::knowing(&[(&ski_of(&own), &own)]);

    fetch_certificate(&ca, &urls(), TIMEOUT, &mut key, &dir.cer())
        .await
        .expect("fetched");

    assert_eq!(key.signing_cert(), Some(own.as_slice()));
    assert_eq!(std::fs::read(dir.cer()).unwrap(), own);
    // Only the certificate is in the folder: no temporary file is left behind.
    assert_eq!(dir.files(), ["cashier.cer"]);
    // The CA was asked with every configured address and only with this key's identifiers.
    let candidates = key.subject_key_id_candidates().unwrap();
    let asked = ca.asked();
    assert!(!asked.is_empty() && asked.len() <= 2, "{}", asked.len());
    for (asked_urls, ski) in &asked {
        assert_eq!(asked_urls, &urls());
        assert!(candidates.contains(ski));
    }
    assert_eq!(asked.last().unwrap().1, ski_of(&own));

    // What was saved is what `open` then finds — the next start needs no CA.
    let reopened = with_certificate_file(key_only(), &dir.key()).unwrap();
    assert_eq!(reopened.certificate, CertificateSource::File(dir.cer()));
    assert_eq!(reopened.key.signing_cert(), Some(own.as_slice()));
}

#[tokio::test]
async fn both_identifier_candidates_are_tried_before_giving_up() {
    let dir = Dir::new();
    let mut key = key_only();
    let ca = Ca::knowing(&[]);

    let err = fetch_certificate(&ca, &urls(), TIMEOUT, &mut key, &dir.cer())
        .await
        .unwrap_err();

    assert!(
        matches!(err, FetchCertificateError::NotFound { asked: 2 }),
        "{err:?}"
    );
    let candidates = key.subject_key_id_candidates().unwrap();
    assert_eq!(
        ca.asked().iter().map(|(_, ski)| *ski).collect::<Vec<_>>(),
        candidates.to_vec()
    );
    assert!(key.certs.is_empty());
    assert!(dir.files().is_empty());
}

#[tokio::test]
async fn a_certificate_the_ca_returns_for_another_key_is_refused_and_not_saved() {
    let dir = Dir::new();
    let mut key = key_only();
    let [first, second, third, fourth] = key.subject_key_id_candidates().unwrap();
    // A CA that answers this key's identifiers with somebody else's certificate.
    let ca = Ca::knowing(&[
        (&first, SOMEBODY_ELSES_SIGNING_CERT),
        (&second, SOMEBODY_ELSES_SIGNING_CERT),
        (&third, SOMEBODY_ELSES_SIGNING_CERT),
        (&fourth, SOMEBODY_ELSES_SIGNING_CERT),
    ]);

    let err = fetch_certificate(&ca, &urls(), TIMEOUT, &mut key, &dir.cer())
        .await
        .unwrap_err();

    assert!(
        matches!(
            err,
            FetchCertificateError::Refused(ContainerError::CertificateNotForThisKey)
        ),
        "{err:?}"
    );
    assert!(key.certs.is_empty());
    assert!(dir.files().is_empty());
}

#[tokio::test]
async fn a_certificate_for_this_key_that_is_not_a_signing_certificate_is_refused_and_not_saved() {
    let dir = Dir::new();
    let mut key = key_only();
    let agreement_only = certificate_for(&key, SOMEBODY_ELSES_AGREEMENT_CERT);
    let ca = Ca::knowing(&[(&ski_of(&agreement_only), &agreement_only)]);

    let err = fetch_certificate(&ca, &urls(), TIMEOUT, &mut key, &dir.cer())
        .await
        .unwrap_err();

    assert!(
        matches!(err, FetchCertificateError::NotASigningCertificate),
        "{err:?}"
    );
    assert!(key.certs.is_empty());
    assert!(dir.files().is_empty());
}

#[tokio::test]
async fn with_no_ca_address_nothing_is_asked() {
    let dir = Dir::new();
    let mut key = key_only();
    let own = own_certificate(&key);
    let ca = Ca::knowing(&[(&ski_of(&own), &own)]);

    let err = fetch_certificate(&ca, &[], TIMEOUT, &mut key, &dir.cer())
        .await
        .unwrap_err();

    assert!(
        matches!(err, FetchCertificateError::NoCaAddresses),
        "{err:?}"
    );
    assert!(ca.asked().is_empty());
    assert!(dir.files().is_empty());
}

#[tokio::test]
async fn a_certificate_that_cannot_be_saved_is_reported_with_the_path() {
    let dir = Dir::new();
    let mut key = key_only();
    let own = own_certificate(&key);
    let ca = Ca::knowing(&[(&ski_of(&own), &own)]);
    let nowhere = dir.0.path().join("no-such-folder").join("cashier.cer");

    let err = fetch_certificate(&ca, &urls(), TIMEOUT, &mut key, &nowhere)
        .await
        .unwrap_err();

    assert!(
        matches!(&err, FetchCertificateError::Save { path, .. } if *path == nowhere),
        "{err:?}"
    );
    assert!(dir.files().is_empty());
}

// ── what an operator command does with a key it has just opened ──────────────────────────────

#[tokio::test]
async fn a_key_without_its_certificate_gets_it_fetched_and_one_that_has_it_is_left_alone() {
    let dir = Dir::new();
    let own = own_certificate(&key_only());
    let ca = Ca::knowing(&[(&ski_of(&own), &own)]);

    // Missing: fetched, saved where it was expected, and the opened key now has it.
    let mut opened = with_certificate_file(key_only(), &dir.key()).unwrap();
    let saved = fetch_certificate_if_missing(&ca, &urls(), TIMEOUT, &mut opened)
        .await
        .unwrap();
    assert_eq!(saved, Some(dir.cer()));
    assert_eq!(opened.certificate, CertificateSource::File(dir.cer()));
    assert_eq!(opened.key.signing_cert(), Some(own.as_slice()));
    assert_eq!(std::fs::read(dir.cer()).unwrap(), own);
    let asked_so_far = ca.asked().len();

    // Beside the key already: nothing is asked, nothing is written.
    let mut opened = with_certificate_file(key_only(), &dir.key()).unwrap();
    assert_eq!(
        fetch_certificate_if_missing(&ca, &urls(), TIMEOUT, &mut opened)
            .await
            .unwrap(),
        None
    );
    // In the container: the same.
    let mut in_container = OpenedKey {
        key: key_only(),
        certificate: CertificateSource::Container,
    };
    assert_eq!(
        fetch_certificate_if_missing(&ca, &urls(), TIMEOUT, &mut in_container)
            .await
            .unwrap(),
        None
    );
    assert_eq!(ca.asked().len(), asked_so_far);
    assert_eq!(dir.files(), ["cashier.cer"]);
}

#[tokio::test]
async fn a_fetch_that_fails_leaves_the_key_marked_as_missing_its_certificate() {
    let dir = Dir::new();
    let ca = Ca::knowing(&[]);
    let mut opened = with_certificate_file(key_only(), &dir.key()).unwrap();

    let err = fetch_certificate_if_missing(&ca, &urls(), TIMEOUT, &mut opened)
        .await
        .unwrap_err();

    assert!(
        matches!(err, FetchCertificateError::NotFound { .. }),
        "{err:?}"
    );
    assert_eq!(
        opened.certificate,
        CertificateSource::Missing {
            expected: dir.cer()
        }
    );
    assert!(dir.files().is_empty());
}

// ── `admin add-operator`: the certificate is fetched with the CA addresses of the database ───

mod add_operator {
    use super::*;
    use prro::admin::{fetch_missing_operator_certificate, AdminError};

    async fn pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = prro::db::open_pool(&dir.path().join("m.db"))
            .await
            .expect("open_pool");
        (dir, pool)
    }

    #[tokio::test]
    async fn a_key_only_container_gets_its_certificate_from_the_configured_cas() {
        let (_db, pool) = pool().await;
        let dir = Dir::new();
        let own = own_certificate(&key_only());
        let ca = Ca::knowing(&[(&ski_of(&own), &own)]);
        let opened = with_certificate_file(key_only(), &dir.key()).unwrap();

        let saved = fetch_missing_operator_certificate(&pool, &ca, Some(opened))
            .await
            .unwrap();

        assert_eq!(saved, Some(dir.cer()));
        assert_eq!(std::fs::read(dir.cer()).unwrap(), own);
        // The addresses asked are the database's, in priority order — the tax service first.
        let (asked_urls, _) = &ca.asked()[0];
        let configured: Vec<String> = sqlx::query_scalar(
            "SELECT cmp_url FROM ca_endpoints WHERE enabled = 1 ORDER BY priority ASC",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(asked_urls, &configured);
        assert_eq!(asked_urls[0], "http://acskidd.gov.ua:80/services/cmp/");
    }

    #[tokio::test]
    async fn nothing_is_asked_when_there_is_nothing_to_fetch() {
        let (_db, pool) = pool().await;
        let dir = Dir::new();
        let own = own_certificate(&key_only());
        let ca = Ca::knowing(&[(&ski_of(&own), &own)]);

        // A key file that could not be opened at all: left to `verify_operator_key`.
        assert_eq!(
            fetch_missing_operator_certificate(&pool, &ca, None)
                .await
                .unwrap(),
            None
        );
        // A container that carries its certificate.
        let in_container = OpenedKey {
            key: key_only(),
            certificate: CertificateSource::Container,
        };
        assert_eq!(
            fetch_missing_operator_certificate(&pool, &ca, Some(in_container))
                .await
                .unwrap(),
            None
        );
        // A certificate already beside the key.
        std::fs::write(dir.cer(), &own).unwrap();
        let beside = with_certificate_file(key_only(), &dir.key()).unwrap();
        assert_eq!(
            fetch_missing_operator_certificate(&pool, &ca, Some(beside))
                .await
                .unwrap(),
            None
        );

        assert!(ca.asked().is_empty());
    }

    #[tokio::test]
    async fn a_certificate_no_ca_returns_stops_add_operator_with_the_reason() {
        let (_db, pool) = pool().await;
        let dir = Dir::new();
        let ca = Ca::knowing(&[]);
        let opened = with_certificate_file(key_only(), &dir.key()).unwrap();

        let err = fetch_missing_operator_certificate(&pool, &ca, Some(opened))
            .await
            .unwrap_err();

        match err {
            AdminError::Infrastructure(message) => {
                assert!(
                    message.starts_with("the key file carries no certificate and it could not be fetched from the CA:"),
                    "{message}"
                );
                assert!(
                    message.contains("24 configured CA address(es)"),
                    "{message}"
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(dir.files().is_empty());
    }
}
