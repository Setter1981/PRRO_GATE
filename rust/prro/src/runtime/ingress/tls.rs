//! The certificate a register's listener speaks HTTPS with (`ingress_caller_settings.tls`, off by
//! default): where it lies, how it is made, read and judged. What a listener does with it is
//! [`super::accept`]; when it is read — `runtime::page_listeners`; who changes it — `admin_tls`.
//!
//! * **Files, never rows** ([`Files`]): `tls/<fiscal number>.crt` and `.key` (PEM) beside the
//!   database, so that no copy of the database carries a private key. On Unix the folder is 0700 and
//!   the key 0600. On Windows they inherit the database folder's rights, which the installation sets
//!   to the system and the administrators only.
//! * **Two sources**: self-made ([`make`]) or a person's own ([`read`] checks them). The certificate's
//!   subject tells one from the other.
//! * **The key is told to nobody**: no error, log line or `Debug` of this module carries a byte of its
//!   file, and [`public_pem`] is written from the parsed certificates, never copied from a file.
//!
//! TLS 1.2 and 1.3, HTTP/1.1, with the `ring` provider named explicitly: the process-wide default,
//! which the tax service's channel sets, is neither needed nor changed.

use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, Months, Utc};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use thiserror::Error;
use x509_cert::der::pem::{encode_string, LineEnding};
use x509_cert::der::Decode;
use x509_cert::ext::pkix::name::GeneralName;
use x509_cert::ext::pkix::SubjectAltName;
use zeroize::Zeroizing;

/// How a self-made certificate's subject begins; the register's number follows.
const SELF_MADE: &str = "PRRO gateway register listener";
/// A self-made certificate is valid this long. Nobody but its register's programs trusts it, so a
/// short life would only stop the till one day.
const SELF_MADE_YEARS: u32 = 10;
/// From this many days before a certificate's end a person is told ([`About::ends_soon`]).
pub const TOLD_BEFORE_DAYS: i64 = 60;

/// Where the certificate and the key of a register's listener lie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    database: PathBuf,
    pub folder: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Files {
    /// Beside the database `main` is open on.
    pub fn of(main: &SqlitePool, fiscal_number: &str) -> Self {
        let database = main.connect_options().get_filename().to_path_buf();
        let folder = database.with_file_name("tls");
        Self {
            database,
            cert: folder.join(format!("{fiscal_number}.crt")),
            key: folder.join(format!("{fiscal_number}.key")),
            folder,
        }
    }

    /// Neither file is there.
    pub fn absent(&self) -> bool {
        [&self.cert, &self.key]
            .iter()
            .all(|f| f.symlink_metadata().is_err())
    }

    /// The certificate and the key, checked against each other.
    pub fn load(&self) -> Result<Identity, Wrong> {
        read(&self.cert, &self.key).map(|(identity, _)| identity)
    }

    /// The certificate alone.
    pub fn about(&self) -> Result<About, Wrong> {
        certificates(&self.cert).map(|(_, about)| about)
    }

    /// Put `new` in the place of what is there, which is kept beside once, as `.old`. A reader never
    /// finds a file missing; between the two renames it may find a pair that does not match, so
    /// whoever serves reads once more before it believes that ([`Self::load_patiently`]).
    pub fn put(&self, new: &Pair) -> io::Result<()> {
        make_private_folder(&self.folder)?;
        self.leave_to_the_service(&self.folder)?;
        let old = |file: &Path| with_suffix(file, ".old");
        for file in [&self.key, &self.cert] {
            if file.exists() {
                std::fs::copy(file, old(file))?;
            }
        }
        let had = self.key.exists();
        let key = write_beside(&self.key, new.key_pem.as_bytes())?;
        let cert = write_beside(&self.cert, new.cert_pem.as_bytes())?;
        self.leave_to_the_service(&key)?;
        self.leave_to_the_service(&cert)?;
        std::fs::rename(key, &self.key)?;
        std::fs::rename(cert, &self.cert).inspect_err(|_| {
            // The pair that was there goes on being a pair.
            if had {
                let _ = std::fs::copy(old(&self.key), &self.key);
            }
        })
    }

    /// On Unix a command run by the administrator makes files only the administrator could read: they
    /// are given to the owner of the database, whom the service runs as.
    fn leave_to_the_service(&self, made: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{chown, MetadataExt};
            let service = std::fs::metadata(&self.database)?;
            if std::fs::metadata(made)?.uid() != service.uid() {
                chown(made, Some(service.uid()), Some(service.gid()))?;
            }
        }
        #[cfg(not(unix))]
        let _ = made;
        Ok(())
    }

    /// [`Self::load`]; a failure is believed only when it is there a moment later too.
    pub async fn load_patiently(&self) -> Result<Identity, Wrong> {
        if let Ok(identity) = self.load() {
            return Ok(identity);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        self.load()
    }
}

fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn make_private_folder(folder: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700).create(folder)?;
        // One that was there already, made by hand.
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    builder.create(folder)
}

/// Write `text` whole into a new file beside `file`, for its owner only.
fn write_beside(file: &Path, text: &[u8]) -> io::Result<PathBuf> {
    let new = with_suffix(file, ".new");
    match std::fs::remove_file(&new) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&new)?;
    out.write_all(text)?;
    out.sync_all()?;
    Ok(new)
}

/// What is wrong with a certificate or its key. Says which file and why, never what is in it.
#[derive(Debug, Error)]
pub enum Wrong {
    #[error("{} is missing", .0.display())]
    Missing(PathBuf),
    #[error("{} cannot be read: {1}", .0.display())]
    Unreadable(PathBuf, io::Error),
    #[error("{} holds no certificate (PEM, \"BEGIN CERTIFICATE\")", .0.display())]
    NoCertificate(PathBuf),
    #[error("certificate {1} in {} is damaged", .0.display())]
    Damaged(PathBuf, usize),
    #[error(
        "{} holds no private key that can be read (PEM; one protected by a password has to be \
         saved without it)",
        .0.display()
    )]
    NoKey(PathBuf),
    #[error("the private key is not the certificate's own: {0} do not belong together")]
    NotAPair(String),
    #[error("the private key or the certificate is of a kind HTTPS cannot use here (RSA, ECDSA P-256 / P-384 and Ed25519 can)")]
    UnusableKey,
    #[error("the certificate ended on {}", day(.0))]
    Ended(DateTime<Utc>),
    #[error("the certificate is valid only from {}", day(.0))]
    NotYet(DateTime<Utc>),
    #[error("{0:?} is neither a DNS name in Latin letters nor an address")]
    Name(String),
    #[error("a certificate could not be made: {0}")]
    NotMade(String),
}

/// A day as people read it.
pub fn day(at: &DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

/// What may be told of a certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct About {
    /// SHA-256 of the certificate (its DER form), lower-case hex.
    pub fingerprint: String,
    /// The DNS names and the addresses it is for, as it lists them.
    pub names: Vec<String>,
    pub valid_from: DateTime<Utc>,
    pub valid_until: DateTime<Utc>,
    /// Made by the gateway ([`make`]); otherwise it is the person's.
    pub self_made: bool,
}

impl About {
    /// The one answer to "must a person be told of its end": from [`TOLD_BEFORE_DAYS`] before it, and
    /// after it.
    pub fn ends_soon(&self, now: DateTime<Utc>) -> bool {
        self.valid_until - now <= Duration::days(TOLD_BEFORE_DAYS)
    }

    fn of(certificate: &CertificateDer<'_>) -> Option<Self> {
        let parsed = x509_cert::Certificate::from_der(certificate).ok()?;
        let tbs = &parsed.tbs_certificate;
        let at = |time: x509_cert::time::Time| {
            let since = time.to_unix_duration();
            DateTime::from_timestamp(i64::try_from(since.as_secs()).ok()?, 0)
        };
        let listed = tbs.get::<SubjectAltName>().ok()?.map(|(_, names)| names.0);
        let names = listed.unwrap_or_default().iter().filter_map(name).collect();
        let subject = tbs.subject.to_string();
        Some(Self {
            fingerprint: hex(&Sha256::digest(certificate)),
            names,
            valid_from: at(tbs.validity.not_before)?,
            valid_until: at(tbs.validity.not_after)?,
            self_made: tbs.subject == tbs.issuer && subject.contains(SELF_MADE),
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn name(listed: &GeneralName) -> Option<String> {
    match listed {
        GeneralName::DnsName(name) => Some(name.as_str().to_string()),
        GeneralName::IpAddress(address) => {
            let bytes = address.as_bytes();
            let v4 = <[u8; 4]>::try_from(bytes).map(IpAddr::from);
            let v6 = <[u8; 16]>::try_from(bytes).map(IpAddr::from);
            v4.or(v6).ok().map(|ip| ip.to_string())
        }
        _ => None,
    }
}

/// A certificate with its key, ready to serve. Its `Debug` tells what may be told. Two are the same
/// when their certificates are, the chain included: the key is the certificate's own.
pub struct Identity {
    pub about: About,
    /// The certificates, as PEM ([`public_pem`]).
    public: String,
    pub(super) config: Arc<ServerConfig>,
}

impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        self.public == other.public
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.about.fmt(f)
    }
}

/// A certificate (with its chain) and its key as they are written into [`Files`].
pub struct Pair {
    pub cert_pem: String,
    key_pem: Zeroizing<String>,
}

fn file(path: &Path) -> Result<Zeroizing<Vec<u8>>, Wrong> {
    match std::fs::read(path) {
        Ok(text) => Ok(Zeroizing::new(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Wrong::Missing(path.into())),
        Err(e) => Err(Wrong::Unreadable(path.into(), e)),
    }
}

/// The chain in the file `path`, the listener's own certificate first, and what may be told of that.
fn certificates(path: &Path) -> Result<(Vec<CertificateDer<'static>>, About), Wrong> {
    let text = file(path)?;
    let mut chain = Vec::new();
    let mut own = None;
    for (n, certificate) in CertificateDer::pem_slice_iter(&text).enumerate() {
        let damaged = || Wrong::Damaged(path.into(), n + 1);
        let certificate = certificate.map_err(|_| damaged())?;
        let about = About::of(&certificate).ok_or_else(damaged)?;
        own.get_or_insert(about);
        chain.push(certificate);
    }
    match own {
        Some(about) => Ok((chain, about)),
        None => Err(Wrong::NoCertificate(path.into())),
    }
}

/// Read a certificate and its key: everything that would keep a listener from serving with them is
/// refused by name. An end that has passed is not: such a certificate is still served, and the caller
/// decides ([`usable_from_now`] is for a new one).
pub fn read(cert: &Path, key: &Path) -> Result<(Identity, Pair), Wrong> {
    let (chain, about) = certificates(cert)?;
    // The reader's own words may quote the file: they are not repeated.
    let private =
        PrivateKeyDer::from_pem_slice(&file(key)?).map_err(|_| Wrong::NoKey(key.into()))?;
    let pair = Pair {
        cert_pem: public_pem(&chain),
        key_pem: key_pem(&private).ok_or_else(|| Wrong::NoKey(key.into()))?,
    };
    let config = config(chain, private).map_err(|e| match e {
        rustls::Error::InconsistentKeys(_) => {
            Wrong::NotAPair(format!("{} and {}", cert.display(), key.display()))
        }
        _ => Wrong::UnusableKey,
    })?;
    let identity = Identity {
        about,
        public: pair.cert_pem.clone(),
        config: Arc::new(config),
    };
    Ok((identity, pair))
}

fn config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Whether a certificate may be taken into use at `now`.
pub fn usable_from_now(about: &About, now: DateTime<Utc>) -> Result<(), Wrong> {
    if about.valid_until <= now {
        return Err(Wrong::Ended(about.valid_until));
    }
    if about.valid_from > now {
        return Err(Wrong::NotYet(about.valid_from));
    }
    Ok(())
}

/// The certificates of `chain` as PEM: what is public, and nothing else.
fn public_pem(chain: &[CertificateDer<'_>]) -> String {
    chain
        .iter()
        .filter_map(|c| encode_string("CERTIFICATE", LineEnding::LF, c).ok())
        .collect()
}

/// The public certificate in `files`, to be given to the calling programs.
pub fn export(files: &Files) -> Result<(String, About), Wrong> {
    let (chain, about) = certificates(&files.cert)?;
    Ok((public_pem(&chain), about))
}

fn key_pem(key: &PrivateKeyDer<'_>) -> Option<Zeroizing<String>> {
    let label = match key {
        PrivateKeyDer::Pkcs8(_) => "PRIVATE KEY",
        PrivateKeyDer::Pkcs1(_) => "RSA PRIVATE KEY",
        PrivateKeyDer::Sec1(_) => "EC PRIVATE KEY",
        _ => return None,
    };
    encode_string(label, LineEnding::LF, key.secret_der())
        .ok()
        .map(Zeroizing::new)
}

/// Make a certificate for the listener of `fiscal_number` that vouches for itself: ECDSA P-256, valid
/// from yesterday (a caller's clock may be behind) for [`SELF_MADE_YEARS`], for `names`.
pub fn make(fiscal_number: &str, names: &[String], now: DateTime<Utc>) -> Result<Pair, Wrong> {
    let not_made = |e: rcgen::Error| Wrong::NotMade(e.to_string());
    let at = |at: DateTime<Utc>| {
        time::OffsetDateTime::from_unix_timestamp(at.timestamp())
            .map_err(|e| Wrong::NotMade(e.to_string()))
    };
    let until = now
        .checked_add_months(Months::new(12 * SELF_MADE_YEARS))
        .ok_or_else(|| Wrong::NotMade("this computer's clock is wrong".into()))?;
    let mut params = rcgen::CertificateParams::new(names.to_vec()).map_err(not_made)?;
    let mut subject = rcgen::DistinguishedName::new();
    subject.push(
        rcgen::DnType::CommonName,
        format!("{SELF_MADE} {fiscal_number}"),
    );
    params.distinguished_name = subject;
    // Not an authority: a program that trusts it trusts this listener and nothing else.
    params.is_ca = rcgen::IsCa::ExplicitNoCa;
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = at(now - Duration::days(1))?;
    params.not_after = at(until)?;
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(not_made)?;
    let certificate = params.self_signed(&key).map_err(not_made)?;
    let der = Zeroizing::new(key.serialize_der());
    let key_pem = encode_string("PRIVATE KEY", LineEnding::LF, &der)
        .map_err(|e| Wrong::NotMade(e.to_string()))?;
    Ok(Pair {
        cert_pem: public_pem(&[certificate.der().clone()]),
        key_pem: Zeroizing::new(key_pem),
    })
}

/// A name a person gives for a self-made certificate, as the certificate lists it.
pub fn name_form(given: &str) -> Result<String, Wrong> {
    let wrong = || Wrong::Name(given.to_string());
    let bare = given
        .strip_prefix('[')
        .and_then(|g| g.strip_suffix(']'))
        .unwrap_or(given);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(ip.to_string());
    }
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let is_name = given.len() <= 253 && given.split('.').all(label);
    // Digits and dots alone are an address written wrong, never a name.
    if !is_name || given.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err(wrong());
    }
    Ok(given.to_ascii_lowercase())
}

/// The names of a self-made certificate: this computer's own, its addresses of this moment, and
/// `given`. A computer's name a certificate cannot carry (Cyrillic) is left out.
pub fn names(given: &[String]) -> Vec<String> {
    let mut names: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec();
    let host = crate::telemetry::sysinfo::host_name().and_then(|h| name_form(&h).ok());
    let addresses = addresses().into_iter().map(|ip| ip.to_string());
    for name in host
        .into_iter()
        .chain(addresses)
        .chain(given.iter().cloned())
    {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// The addresses of this computer other computers may reach it by.
fn addresses() -> Vec<IpAddr> {
    #[cfg(target_os = "linux")]
    let mut found: Vec<IpAddr> = {
        let of = |file: &str| std::fs::read_to_string(file).unwrap_or_default();
        let v4 = v4_addresses(&of("/proc/net/fib_trie")).into_iter();
        let v6 = v6_addresses(&of("/proc/net/if_inet6")).into_iter();
        v4.map(IpAddr::from).chain(v6.map(IpAddr::from)).collect()
    };
    // Windows answers a question about its own name with every address of the computer.
    #[cfg(not(target_os = "linux"))]
    let mut found: Vec<IpAddr> = {
        use std::net::ToSocketAddrs;
        crate::telemetry::sysinfo::host_name()
            .and_then(|host| (host, 0).to_socket_addrs().ok())
            .map(|found| found.map(|a| a.ip()).collect())
            .unwrap_or_default()
    };
    // An address of one network segment only is of no use without the name of the interface.
    found.retain(|ip| match ip {
        IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local(),
        IpAddr::V6(ip) => !ip.is_loopback() && ip.segments()[0] & 0xffc0 != 0xfe80,
    });
    found.sort_unstable();
    found.dedup();
    found
}

/// The computer's own addresses in Linux's routing tree: the leaves marked `/32 host LOCAL`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn v4_addresses(fib_trie: &str) -> Vec<Ipv4Addr> {
    let mut leaf: Option<Ipv4Addr> = None;
    let mut found = Vec::new();
    for line in fib_trie.lines().map(str::trim) {
        if let Some(address) = line.strip_prefix("|-- ") {
            leaf = address.parse().ok();
        } else if line == "/32 host LOCAL" {
            found.extend(leaf);
        }
    }
    found
}

/// The computer's own addresses in Linux's list: 32 hex digits at the beginning of a line.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn v6_addresses(if_inet6: &str) -> Vec<Ipv6Addr> {
    if_inet6
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|hex| hex.len() == 32)
        .filter_map(|hex| u128::from_str_radix(hex, 16).ok())
        .map(Ipv6Addr::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_addresses_are_read_as_linux_writes_them() {
        let fib_trie =
            "Main:\n  +-- 0.0.0.0/0 3 1 5\n        |-- 0.0.0.0\n           /0 universe UNICAST\n\
                        \x20       |-- 192.0.2.155\n           /32 host LOCAL\n\
                        \x20          |-- 127.0.0.0\n              /8 host LOCAL\n\
                        \x20          |-- 127.0.0.1\n              /32 host LOCAL\n\
                        \x20       |-- 192.0.2.255\n           /32 link BROADCAST\n\
                        \x20          |-- 198.51.100.1\n              /32 universe UNICAST\n";
        assert_eq!(
            v4_addresses(fib_trie),
            ["192.0.2.155", "127.0.0.1"].map(|a| a.parse::<Ipv4Addr>().unwrap())
        );
        let if_inet6 = "20010db8c0140f6e0000000000000001 02 40 00 80     eth0\n\
                        fe8000000000000090000afffebe7a5a 02 40 20 80     eth0\n";
        assert_eq!(
            v6_addresses(if_inet6),
            [
                "2001:db8:c014:f6e::1".parse::<Ipv6Addr>().unwrap(),
                "fe80::9000:aff:febe:7a5a".parse().unwrap()
            ]
        );
    }

    #[test]
    fn a_name_is_a_dns_name_or_an_address() {
        for (given, listed) in [
            ("Till.Shop.example", "till.shop.example"),
            ("KASA_1", "kasa_1"),
            ("192.0.2.7", "192.0.2.7"),
            ("[2001:DB8::0:1]", "2001:db8::1"),
        ] {
            assert_eq!(name_form(given).unwrap(), listed, "{given}");
        }
        for wrong in [
            "",
            "каса",
            "a b",
            "https://till",
            "till:18080",
            "till..shop",
            "192.0.2",
            "192.0.2.256",
            "*.shop.example",
        ] {
            assert!(name_form(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn a_person_is_told_from_sixty_days_before_the_end() {
        let ends = |seconds: i64| {
            let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
            let about = About {
                fingerprint: String::new(),
                names: Vec::new(),
                valid_from: now,
                valid_until: now + Duration::days(60) + Duration::seconds(seconds),
                self_made: true,
            };
            about.ends_soon(now)
        };
        assert!(!ends(1));
        assert!(ends(0));
        assert!(ends(-90 * 24 * 3600), "after the end too");
    }
}
