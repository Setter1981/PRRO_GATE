//! `init`: a local CA and a server certificate for exactly the test server's name, made on this
//! computer; and loading that server certificate and its key for `run`.
//!
//! * The CA is name-constrained (RFC 5280 §4.2.1.10, a critical extension): it may only vouch
//!   for `cabinet.tax.gov.ua`. A client that trusts it trusts nothing else because of it.
//! * Keys: ECDSA P-256, signatures ECDSA with SHA-256. The `ring` backend generates ECDSA, not
//!   RSA keys; P-256 / SHA-256 is offered by every TLS 1.2 client of the last decade (the gRPC
//!   library's default cipher list has ECDHE-ECDSA-AES128/256-GCM).
//! * Files: `bridge-ca.pem` (the CA certificate — the ONLY file anyone else needs), and in the
//!   same folder `bridge-ca.key`, `bridge-server.pem`, `bridge-server.key`. Keys are written
//!   only there (owner-only on Unix); nothing is installed into any certificate store. `init`
//!   never overwrites: if any of the four files exists it refuses and changes nothing.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, KeyPair, KeyUsagePurpose, NameConstraints, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use time::{Duration, OffsetDateTime};

use crate::scope::UPSTREAM_NAME;

pub const CA_CERT: &str = "bridge-ca.pem";
pub const CA_KEY: &str = "bridge-ca.key";
pub const SERVER_CERT: &str = "bridge-server.pem";
pub const SERVER_KEY: &str = "bridge-server.key";
/// The name every CA the bridge makes carries (its subject's common name). Also how a CA of the
/// bridge is recognised in another program's trusted roots when its own `bridge-ca.pem` cannot
/// be read.
pub const CA_COMMON_NAME: &str = "PRRO stand TLS bridge CA (local, cabinet.tax.gov.ua only)";
/// Both certificates: from a day back (a client clock a little behind) for three years.
const VALID_DAYS: i64 = 3 * 365;

/// The CA and its key, in memory.
pub struct Ca {
    pub cert: rcgen::Certificate,
    pub key: KeyPair,
}

/// What `init` wrote.
#[derive(Debug)]
pub struct Written {
    pub files: [PathBuf; 4],
    pub valid_until: OffsetDateTime,
}

fn validity(params: &mut CertificateParams, now: OffsetDateTime) {
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(VALID_DAYS);
}

fn common_name(text: &str) -> DistinguishedName {
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, text);
    name
}

/// A new CA that may sign for [`UPSTREAM_NAME`] only (`nameConstraints`), and for no CA below
/// it (`pathLen 0`).
pub fn new_ca(now: OffsetDateTime) -> Result<Ca, rcgen::Error> {
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.distinguished_name = common_name(CA_COMMON_NAME);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![GeneralSubtree::DnsName(UPSTREAM_NAME.to_owned())],
        excluded_subtrees: Vec::new(),
    });
    validity(&mut params, now);
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let cert = params.self_signed(&key)?;
    Ok(Ca { cert, key })
}

/// A server certificate for `name`, signed by `ca`.
pub fn new_server(
    ca: &Ca,
    name: &str,
    now: OffsetDateTime,
) -> Result<(rcgen::Certificate, KeyPair), rcgen::Error> {
    let mut params = CertificateParams::new(vec![name.to_owned()])?;
    params.distinguished_name = common_name(name);
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    validity(&mut params, now);
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let cert = params.signed_by(&key, &ca.cert, &ca.key)?;
    Ok((cert, key))
}

/// The four files `init` writes, in `dir`.
pub fn files(dir: &Path) -> [PathBuf; 4] {
    [CA_CERT, CA_KEY, SERVER_CERT, SERVER_KEY].map(|name| dir.join(name))
}

/// How many of the four files are in `dir` (0 or 4 are whole states; anything else is not).
pub fn keys_present(dir: &Path) -> usize {
    files(dir)
        .iter()
        .filter(|path| path.symlink_metadata().is_ok())
        .count()
}

/// `init --dir`: refuses if any of the four files exists (keys are never overwritten);
/// otherwise generates the CA and the server certificate and writes the four files, keys
/// first, each created new.
pub fn init(dir: &Path) -> Result<Written, String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: cannot create: {e}", dir.display()))?;
    let files = files(dir);
    if let Some(existing) = files.iter().find(|path| path.symlink_metadata().is_ok()) {
        return Err(format!(
            "{} already exists: init never overwrites keys, nothing was changed. To start over \
             with a new CA, delete the four bridge-* files in that folder (and take the old CA \
             out of the client program's trusted roots)",
            existing.display()
        ));
    }
    let now = OffsetDateTime::now_utc();
    let ca = new_ca(now).map_err(|e| format!("cannot make the CA: {e}"))?;
    let (server, server_key) = new_server(&ca, UPSTREAM_NAME, now)
        .map_err(|e| format!("cannot make the server certificate: {e}"))?;
    let [ca_cert, ca_key, server_cert, server_key_file] = &files;
    write_new(ca_key, &ca.key.serialize_pem(), true)?;
    write_new(server_key_file, &server_key.serialize_pem(), true)?;
    write_new(ca_cert, &ca.cert.pem(), false)?;
    write_new(server_cert, &server.pem(), false)?;
    Ok(Written {
        files,
        valid_until: now + Duration::days(VALID_DAYS),
    })
}

/// Creates `path` (never replaces it) and writes `text`. A key is owner-only on Unix; on
/// Windows it has the folder's permissions.
fn write_new(path: &Path, text: &str, secret: bool) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = secret;
    let mut file = options
        .open(path)
        .map_err(|e| format!("{}: cannot create: {e}", path.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("{}: cannot write: {e}", path.display()))
}

/// The bridge's own certificate and key, as `init` wrote them.
#[derive(Debug)]
pub struct Identity {
    pub chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
}

impl Identity {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let cert_path = dir.join(SERVER_CERT);
        let key_path = dir.join(SERVER_KEY);
        let hint = format!(
            "run `tls-bridge init --dir {}` first, or give the folder init wrote",
            dir.display()
        );
        let chain = CertificateDer::pem_file_iter(&cert_path)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("{}: {e}; {hint}", cert_path.display()))?;
        if chain.is_empty() {
            return Err(format!(
                "{}: no certificate in it; {hint}",
                cert_path.display()
            ));
        }
        let key = PrivateKeyDer::from_pem_file(&key_path)
            .map_err(|e| format!("{}: {e}; {hint}", key_path.display()))?;
        Ok(Self { chain, key })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use rustls::client::danger::ServerCertVerifier;
    use rustls::client::WebPkiServerVerifier;
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::RootCertStore;

    use crate::tests::TempDir;

    /// `leaf` checked for `name` by rustls' WebPKI verifier, with `root` as the only root.
    fn verify(
        root: &CertificateDer<'static>,
        leaf: &CertificateDer<'static>,
        name: &str,
    ) -> Result<(), rustls::Error> {
        let mut store = RootCertStore::empty();
        store.add(root.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider)
            .build()
            .unwrap();
        let name = ServerName::try_from(name.to_owned()).unwrap();
        verifier
            .verify_server_cert(leaf, &[], &name, &[], UnixTime::now())
            .map(|_| ())
    }

    fn read_cert(path: &Path) -> CertificateDer<'static> {
        CertificateDer::from_pem_file(path).unwrap()
    }

    #[test]
    fn init_writes_four_files_and_a_second_init_changes_nothing() {
        let dir = TempDir::new("init-twice");
        let written = init(dir.path()).unwrap();
        let before: Vec<Vec<u8>> = written.files.iter().map(|p| fs::read(p).unwrap()).collect();
        assert!(before[0].starts_with(b"-----BEGIN CERTIFICATE-----"));
        assert!(before[1].starts_with(b"-----BEGIN PRIVATE KEY-----"));
        assert!(before[2].starts_with(b"-----BEGIN CERTIFICATE-----"));
        assert!(before[3].starts_with(b"-----BEGIN PRIVATE KEY-----"));

        assert_eq!(keys_present(dir.path()), 4);
        let refusal = init(dir.path()).expect_err("a second init must refuse");
        assert!(refusal.contains("already exists"), "{refusal}");
        let after: Vec<Vec<u8>> = written.files.iter().map(|p| fs::read(p).unwrap()).collect();
        assert_eq!(before, after, "a refused init changed a file");

        // One file is enough to refuse: the other three are not written either.
        let partial = TempDir::new("init-partial");
        assert_eq!(keys_present(partial.path()), 0);
        fs::write(partial.path().join(SERVER_KEY), b"precious").unwrap();
        assert_eq!(keys_present(partial.path()), 1);
        assert!(init(partial.path()).is_err());
        assert_eq!(
            fs::read(partial.path().join(SERVER_KEY)).unwrap(),
            b"precious"
        );
        for name in [CA_CERT, CA_KEY, SERVER_CERT] {
            assert!(!partial.path().join(name).exists(), "{name} written");
        }
    }

    #[cfg(unix)]
    #[test]
    fn keys_are_for_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("init-modes");
        init(dir.path()).unwrap();
        for name in [CA_KEY, SERVER_KEY] {
            let mode = fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "{name}: {mode:o}");
        }
    }

    #[test]
    fn the_server_certificate_verifies_for_the_test_server_name_only() {
        let dir = TempDir::new("init-verify");
        init(dir.path()).unwrap();
        let ca = read_cert(&dir.path().join(CA_CERT));
        let leaf = read_cert(&dir.path().join(SERVER_CERT));
        verify(&ca, &leaf, UPSTREAM_NAME).expect("valid for cabinet.tax.gov.ua");
        for other in ["prro.tax.gov.ua", "x.cabinet.tax.gov.ua", "localhost"] {
            let error = verify(&ca, &leaf, other).unwrap_err();
            assert!(
                format!("{error:?}").contains("NotValidForName"),
                "{other}: {error:?}"
            );
        }
        // And it is loadable as the bridge's identity.
        let identity = Identity::load(dir.path()).unwrap();
        assert_eq!(identity.chain, [leaf]);
    }

    /// The CA cannot vouch for another name even if its key were used to sign one: the name
    /// constraint makes a verifier refuse it.
    #[test]
    fn the_ca_is_constrained_to_the_test_server_name() {
        let now = OffsetDateTime::now_utc();
        let ca = new_ca(now).unwrap();
        let ca_der = ca.cert.der();
        let (inside, _) = new_server(&ca, UPSTREAM_NAME, now).unwrap();
        verify(ca_der, inside.der(), UPSTREAM_NAME).expect("inside the constraint");
        for outside in ["prro.tax.gov.ua", "evil.example"] {
            let (leaf, _) = new_server(&ca, outside, now).unwrap();
            let error = verify(ca_der, leaf.der(), outside)
                .expect_err("a certificate outside the name constraint was accepted");
            assert!(
                format!("{error:?}").contains("NameConstraint"),
                "{outside}: {error:?}"
            );
        }
    }

    #[test]
    fn loading_from_an_empty_folder_says_run_init() {
        let dir = TempDir::new("load-empty");
        let refusal = Identity::load(dir.path()).expect_err("nothing to load");
        assert!(refusal.contains("tls-bridge init"), "{refusal}");
    }
}
