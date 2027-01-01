//! A calling program that speaks HTTPS as a real one does: it checks the certificate against what it
//! was told to trust, the name it called, and its own clock.
#![allow(dead_code)]

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::caller_stand::{ask_on, Answer};

#[derive(Debug)]
struct Today(DateTime<Utc>);

impl rustls::time_provider::TimeProvider for Today {
    fn current_time(&self) -> Option<UnixTime> {
        let since = u64::try_from(self.0.timestamp()).ok()?;
        Some(UnixTime::since_unix_epoch(std::time::Duration::from_secs(
            since,
        )))
    }
}

/// A calling program.
#[derive(Clone)]
pub struct Program {
    /// PEM; `""` — it trusts nobody.
    pub trusts: String,
    /// The name it calls, and checks the certificate for.
    pub calls: String,
    pub today: DateTime<Utc>,
    pub versions: &'static [&'static rustls::SupportedProtocolVersion],
}

impl Program {
    pub fn trusting(pem: &str) -> Self {
        Self {
            trusts: pem.to_string(),
            calls: "127.0.0.1".into(),
            today: Utc::now(),
            versions: rustls::ALL_VERSIONS,
        }
    }

    pub fn calling(&self, name: &str) -> Self {
        Self {
            calls: name.to_string(),
            ..self.clone()
        }
    }

    /// The handshake over `tcp`.
    pub async fn shake_over(&self, tcp: TcpStream) -> io::Result<TlsStream<TcpStream>> {
        let mut roots = RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(self.trusts.as_bytes()) {
            roots.add(certificate.expect("PEM")).expect("trusted");
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_details(provider, Arc::new(Today(self.today)))
            .with_protocol_versions(self.versions)
            .expect("versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let name = ServerName::try_from(self.calls.clone()).expect("a name");
        TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
    }

    pub async fn shake(&self, addr: SocketAddr) -> io::Result<TlsStream<TcpStream>> {
        self.shake_over(TcpStream::connect(addr).await?).await
    }

    /// One request over its own connection.
    pub async fn ask(
        &self,
        addr: SocketAddr,
        line: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> io::Result<Answer> {
        let tls = self.shake(addr).await?;
        ask_on(tls, &addr.to_string(), line, headers, body).await
    }

    /// Why this program does not trust the listener at `addr`.
    pub async fn refuses(&self, addr: SocketAddr) -> CertificateError {
        let e = self.shake(addr).await.expect_err("it must not trust it");
        match e.get_ref().and_then(|e| e.downcast_ref()) {
            Some(rustls::Error::InvalidCertificate(why)) => why.clone(),
            _ => panic!("not about the certificate: {e}"),
        }
    }
}
