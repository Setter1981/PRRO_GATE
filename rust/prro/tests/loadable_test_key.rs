//! The repository's loadable test key (`prro_crypto/tests/fixtures/test_key40a0.pfx`, password
//! `password`, its certificate `test_key40a0.cer`) goes through the gateway's OWN key path:
//! `key_file::open` (the container + the `.cer` beside it) → `SigningSession::from_extracted`
//! (the production constructor, which refuses a certificate whose end date cannot be read) →
//! a CMS signature from the in-process provider.
//!
//! Tests of commands that load a cashier's key copy the two files into a temporary folder as
//! `<name>.pfx` + `<name>.cer`; see `prro_crypto/tests/loadable_test_key.rs` for how the files
//! are built (public test material, no real CA or person).

use std::path::PathBuf;

use chrono::{TimeZone, Utc};
use prro::crypto::key_file::{open, CertificateSource, KeyFileError};
use prro::crypto::{CryptoProvider, InProcessProvider, SignCmsRequest, SigningSession};

const TEST_KEY: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.pfx");
const TEST_CERT: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.cer");
const PASSWORD: &str = "password";

/// A folder holding `cashier.pfx` (and, when asked, `cashier.cer` beside it).
fn key_folder(with_certificate: bool) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("cashier.pfx");
    std::fs::write(&key, TEST_KEY).unwrap();
    if with_certificate {
        std::fs::write(dir.path().join("cashier.cer"), TEST_CERT).unwrap();
    }
    (dir, key)
}

#[tokio::test]
async fn the_test_key_loads_through_the_gateways_key_path_and_signs() {
    let (dir, key_path) = key_folder(true);

    let opened = open(&key_path, TEST_KEY, PASSWORD).expect("the test key opens");
    assert_eq!(
        opened.certificate,
        CertificateSource::File(dir.path().join("cashier.cer"))
    );
    assert_eq!(opened.key.signing_cert(), Some(TEST_CERT));

    let session = SigningSession::from_extracted("1234567890".into(), opened.key)
        .expect("a production session");
    assert_eq!(session.cert_der(), TEST_CERT);
    assert_eq!(
        session.cert_valid_to(),
        Some(Utc.with_ymd_and_hms(2049, 12, 31, 23, 59, 59).unwrap())
    );

    let cms = InProcessProvider::new()
        .sign_cms_detached(SignCmsRequest {
            session: &session,
            canonical_xml: b"<RQ V=\"1\">loadable test key</RQ>",
            profile: prro_crypto::cms::profile::CmsProfile::Dstu4145WithGost34311Pb,
        })
        .await
        .expect("the session signs");
    assert!(!cms.0.is_empty());
}

#[test]
fn without_its_certificate_the_test_key_has_no_signing_certificate() {
    let (dir, key_path) = key_folder(false);

    let opened = open(&key_path, TEST_KEY, PASSWORD).expect("the key itself opens");
    assert_eq!(
        opened.certificate,
        CertificateSource::Missing {
            expected: dir.path().join("cashier.cer")
        }
    );
    assert!(SigningSession::from_extracted("1234567890".into(), opened.key).is_err());
}

#[test]
fn a_wrong_password_does_not_open_the_test_key() {
    let (_dir, key_path) = key_folder(true);
    let err = open(&key_path, TEST_KEY, "not-the-password")
        .err()
        .expect("a wrong password is refused");
    assert!(matches!(err, KeyFileError::Container(_)), "{err:?}");
}
