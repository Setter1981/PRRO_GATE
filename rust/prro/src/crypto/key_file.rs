//! A key file on disk — and its certificate, when the key container does not carry one.
//!
//! Bank-issued JKS files carry the certificates next to the key. Key-6.dat and many PFX
//! files carry the key ALONE: the certificate then lives at the CA that issued it. For such a
//! key the gateway keeps a local copy of the certificate in a file beside the key, same name,
//! extension `.cer`:
//!
//! ```text
//! D:\keys\cashier.pfx      the key (password-protected)
//! D:\keys\cashier.cer      its certificate (public; fetched from the CA once)
//! ```
//!
//! * [`open`] — what every key load goes through: the container's own certificate if it has
//!   one, else the `.cer` beside it. No network: the service starts and signs with no CA in
//!   reach.
//! * [`fetch_certificate`] — the one-time lookup at the CA by the key's identifier, used by
//!   the operator commands (`admin add-operator`, `doctor --live`), never by the write path.
//!
//! Either way a certificate is accepted only if it is THIS key's
//! (`ExtractedKey::attach_certificate`): a wrong file next to the key is an error, not a
//! signature DPS rejects later.

use std::path::{Path, PathBuf};
use std::time::Duration;

use prro_crypto::interop::prro::containers::{extract_private_key, ContainerError, ExtractedKey};

use super::CryptoProvider;

/// Where a key's certificate comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertificateSource {
    /// The container carries it.
    Container,
    /// The `.cer` file beside the key.
    File(PathBuf),
    /// Nowhere yet: the container has none and the file where it is expected does not exist.
    Missing { expected: PathBuf },
}

/// A key container opened from a file.
pub struct OpenedKey {
    pub key: ExtractedKey,
    pub certificate: CertificateSource,
}

/// Why a key file could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum KeyFileError {
    /// The container itself: wrong password, unknown format, damaged file.
    #[error("{0}")]
    Container(#[from] ContainerError),
    /// The `.cer` beside the key exists but cannot be read from disk.
    #[error("cannot read the certificate file {path}: {reason}")]
    CertificateFileUnreadable { path: PathBuf, reason: String },
    /// The `.cer` beside the key is not this key's certificate (or not a certificate).
    #[error("the certificate file {path} was refused: {reason}")]
    CertificateFileRefused {
        path: PathBuf,
        #[source]
        reason: ContainerError,
    },
}

/// The file the certificate of a key-only container is kept in: beside the key, same name,
/// extension `.cer`. `None` when that would be the key file itself.
pub fn certificate_path(key_path: &Path) -> Option<PathBuf> {
    let candidate = key_path.with_extension("cer");
    (candidate != key_path).then_some(candidate)
}

/// Open the key container `data` (the bytes of `key_path`) with `password`.
///
/// A container that carries certificates is returned as it is — the `.cer` file is not
/// looked at, so it can never override what the bank put into the keystore. A container
/// with NO certificate gets the one from the `.cer` beside it, if that file exists and is
/// this key's; if the file does not exist the key is returned without a certificate and
/// [`CertificateSource::Missing`] says where one is expected.
pub fn open(key_path: &Path, data: &[u8], password: &str) -> Result<OpenedKey, KeyFileError> {
    with_certificate_file(extract_private_key(data, password)?, key_path)
}

/// The second half of [`open`]: give an already extracted key the certificate from the `.cer`
/// beside `key_path`, if — and only if — its container carried none.
pub fn with_certificate_file(
    mut key: ExtractedKey,
    key_path: &Path,
) -> Result<OpenedKey, KeyFileError> {
    if !key.certs.is_empty() {
        return Ok(OpenedKey {
            key,
            certificate: CertificateSource::Container,
        });
    }
    let Some(expected) = certificate_path(key_path) else {
        return Ok(OpenedKey {
            key,
            certificate: CertificateSource::Missing {
                expected: key_path.to_path_buf(),
            },
        });
    };
    let cert_der = match std::fs::read(&expected) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OpenedKey {
                key,
                certificate: CertificateSource::Missing { expected },
            });
        }
        Err(e) => {
            return Err(KeyFileError::CertificateFileUnreadable {
                path: expected,
                reason: e.kind().to_string(),
            });
        }
    };
    key.attach_certificate(cert_der)
        .map_err(|reason| KeyFileError::CertificateFileRefused {
            path: expected.clone(),
            reason,
        })?;
    Ok(OpenedKey {
        key,
        certificate: CertificateSource::File(expected),
    })
}

/// Why a certificate could not be fetched from the CA.
#[derive(Debug, thiserror::Error)]
pub enum FetchCertificateError {
    /// No CA address to ask.
    #[error("no CA address is configured to ask for the certificate")]
    NoCaAddresses,
    /// None of the CAs returned a certificate for this key.
    #[error("none of the {asked} configured CA address(es) returned a certificate for this key")]
    NotFound { asked: usize },
    /// A CA answered with a certificate that is not this key's.
    #[error("a CA returned a certificate that was refused: {0}")]
    Refused(#[source] ContainerError),
    /// The CA's certificate for this key is not a signing certificate.
    #[error("the CA's certificate for this key is not a signing certificate")]
    NotASigningCertificate,
    /// The certificate was fetched but could not be written beside the key.
    #[error("cannot write the certificate to {path}: {reason}")]
    Save { path: PathBuf, reason: String },
}

/// Fetch the certificate of a key-only container from the CA and keep a copy in `save_to`.
///
/// The CA is asked by the key's identifier (`subject_key_id_candidates`: both signs of the
/// public key, each hashed with GOST 34.311 and with Kupyna-256 — a DSTU 7564 CA indexes by
/// the Kupyna one). What comes back is attached only if it is this key's and a signing
/// certificate; then it is written to `save_to` (temporary file + rename, so a half-written
/// certificate is never left under the final name). Network I/O — operator commands only.
pub async fn fetch_certificate(
    provider: &dyn CryptoProvider,
    ca_urls: &[String],
    timeout_per_ca: Duration,
    key: &mut ExtractedKey,
    save_to: &Path,
) -> Result<(), FetchCertificateError> {
    if ca_urls.is_empty() {
        return Err(FetchCertificateError::NoCaAddresses);
    }
    let candidates = key
        .subject_key_id_candidates()
        .ok_or(FetchCertificateError::Refused(
            ContainerError::CertificateNotForThisKey,
        ))?;
    for ski in &candidates {
        // An error here is "this identifier is not known to any of the CAs" just as well as
        // "no CA could be reached" — the provider does not tell them apart; the other
        // candidate is tried either way.
        let Ok(cert) = provider
            .fetch_cert_by_ski(ca_urls, ski, timeout_per_ca)
            .await
        else {
            continue;
        };
        key.attach_certificate(cert.0.clone())
            .map_err(FetchCertificateError::Refused)?;
        if key.signing_cert().is_none() {
            key.certs.clear();
            return Err(FetchCertificateError::NotASigningCertificate);
        }
        return save_atomically(save_to, &cert.0);
    }
    Err(FetchCertificateError::NotFound {
        asked: ca_urls.len(),
    })
}

/// What an operator command does with a key it has just opened: nothing if the key has its
/// certificate (in the container or beside it), otherwise [`fetch_certificate`] into the file
/// where it is expected. Returns that file's path when a certificate was fetched.
pub async fn fetch_certificate_if_missing(
    provider: &dyn CryptoProvider,
    ca_urls: &[String],
    timeout_per_ca: Duration,
    opened: &mut OpenedKey,
) -> Result<Option<PathBuf>, FetchCertificateError> {
    let CertificateSource::Missing { expected } = opened.certificate.clone() else {
        return Ok(None);
    };
    fetch_certificate(
        provider,
        ca_urls,
        timeout_per_ca,
        &mut opened.key,
        &expected,
    )
    .await?;
    opened.certificate = CertificateSource::File(expected.clone());
    Ok(Some(expected))
}

fn save_atomically(path: &Path, bytes: &[u8]) -> Result<(), FetchCertificateError> {
    let failed = |e: std::io::Error| FetchCertificateError::Save {
        path: path.to_path_buf(),
        reason: e.kind().to_string(),
    };
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, bytes).map_err(failed)?;
    std::fs::rename(&temporary, path).map_err(|e| {
        let _ = std::fs::remove_file(&temporary);
        failed(e)
    })
}
