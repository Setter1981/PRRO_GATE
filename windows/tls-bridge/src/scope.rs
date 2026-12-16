//! The hard scope: the tax service's TEST server and nothing else. The name and the ports are
//! constants; there is no flag, config key or environment variable for any of them. The
//! production server (another name) is refused by construction: a ClientHello must name the test
//! server, and the upstream leg connects to the addresses DNS gives for the test server's name
//! and (in `bridge` mode) checks its certificate for that name.

use std::net::SocketAddr;
use std::sync::Arc;

use rustls::RootCertStore;

use crate::log::Log;
use crate::resolve::Resolver;

/// The tax service's TEST server — the only upstream.
pub const UPSTREAM_NAME: &str = "cabinet.tax.gov.ua";
/// Its PRRO API (TLS 1.3 only): the port the cash-register programs use.
pub const UPSTREAM_PORT: u16 = 9443;
/// Its web cabinet (`https://cabinet.tax.gov.ua`): passed through untouched for a browser on
/// this computer, which the hosts line would otherwise cut off.
pub const WEB_PORT: u16 = 443;
/// Where the clients connect once `hosts` sends the test server's name to this computer.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:9443";
/// Where a browser on this computer connects for the web cabinet.
pub const DEFAULT_LISTEN_WEB: &str = "127.0.0.1:443";
/// Environment variables with which the trust-store loader would read roots from a file or a
/// folder instead of the computer's store. Refused at start: the upstream leg trusts this
/// computer's store, nothing else.
pub const TRUST_OVERRIDES: [&str; 2] = ["SSL_CERT_FILE", "SSL_CERT_DIR"];

/// Is the name a ClientHello asked for (SNI) the test server? No name at all is not.
pub fn name_is_in_scope(server_name: Option<&str>) -> bool {
    server_name.is_some_and(|name| name.eq_ignore_ascii_case(UPSTREAM_NAME))
}

/// `--listen`, `--listen-web`: a literal `IP:PORT` on a loopback address, nothing else — the
/// bridge must not be reachable from another computer (as windows/link-relay).
pub fn loopback_address(flag: &str, text: &str) -> Result<SocketAddr, String> {
    let address: SocketAddr = text
        .parse()
        .map_err(|_| format!("{flag} {text}: expected IP:PORT, e.g. {DEFAULT_LISTEN}"))?;
    if !address.ip().is_loopback() {
        return Err(format!(
            "{flag} {text}: must be a loopback address (127.x.x.x or ::1); the bridge may be \
             reachable from this computer only"
        ));
    }
    Ok(address)
}

/// Refuses to start when a trust-store override is set (`lookup` is the environment).
pub fn refuse_trust_overrides(
    lookup: impl Fn(&'static str) -> Option<std::ffi::OsString>,
) -> Result<(), String> {
    match TRUST_OVERRIDES
        .into_iter()
        .find(|name| lookup(name).is_some())
    {
        Some(name) => Err(format!(
            "{name} is set: the bridge checks the test server's certificate against this \
             computer's own trust store only. Start it without {name}"
        )),
        None => Ok(()),
    }
}

/// Where the upstream leg goes and what it trusts. Outside the tests there is ONE way to make
/// it, [`Upstream::real`]: the constant name, resolved when needed ([`Resolver::real`]), and
/// this computer's trust store.
pub struct Upstream {
    resolver: Resolver,
    roots: Arc<RootCertStore>,
    /// Test builds only: the stubs' ports in place of 9443 / 443.
    #[cfg(test)]
    ports: Vec<(u16, u16)>,
}

impl Upstream {
    /// The test server: [`UPSTREAM_NAME`], resolved when a connection needs it (nothing is
    /// resolved here — the bridge starts without a network), and the roots of this computer's
    /// trust store (refused if none, or if [`TRUST_OVERRIDES`] would replace them).
    pub fn real() -> Result<Self, String> {
        refuse_trust_overrides(std::env::var_os)?;
        let found = rustls_native_certs::load_native_certs();
        let mut roots = RootCertStore::empty();
        let (added, _unparsable) = roots.add_parsable_certificates(found.certs);
        if added == 0 {
            let first = found
                .errors
                .first()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default();
            return Err(format!(
                "no trusted root certificate found in this computer's store{first}: the test \
                 server's certificate could not be checked"
            ));
        }
        Ok(Self {
            resolver: Resolver::real(),
            roots: Arc::new(roots),
            #[cfg(test)]
            ports: Vec::new(),
        })
    }

    /// The tests' upstream: a resolver of their own (a lookup that answers the stub's loopback
    /// address, a guard that lets it through) and the stubs' ports. Test builds only — the
    /// shipped program cannot point the bridge anywhere else.
    #[cfg(test)]
    pub(crate) fn for_tests(
        resolver: Resolver,
        ports: Vec<(u16, u16)>,
        roots: RootCertStore,
    ) -> Self {
        Self {
            resolver,
            roots: Arc::new(roots),
            ports,
        }
    }

    /// The addresses to connect to for `port` ([`UPSTREAM_PORT`] or [`WEB_PORT`]), in order;
    /// an error (the reason) when there is none.
    pub async fn addresses(&self, port: u16, log: &Log) -> Result<Vec<SocketAddr>, String> {
        let port = self.port(port);
        let ips = self.resolver.addresses(log).await?;
        Ok(ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect())
    }

    fn port(&self, asked: u16) -> u16 {
        #[cfg(test)]
        if let Some(&(_, stub)) = self.ports.iter().find(|(port, _)| *port == asked) {
            return stub;
        }
        asked
    }

    pub fn resolver(&self) -> &Resolver {
        &self.resolver
    }

    pub fn roots(&self) -> &Arc<RootCertStore> {
        &self.roots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_upstream_is_the_test_server_by_construction() {
        assert_eq!(UPSTREAM_NAME, "cabinet.tax.gov.ua");
        assert_eq!(UPSTREAM_PORT, 9443);
        assert_eq!(WEB_PORT, 443);
        assert!(name_is_in_scope(Some("cabinet.tax.gov.ua")));
        assert!(name_is_in_scope(Some("CABINET.Tax.Gov.UA")));
        for other in [
            Some("prro.tax.gov.ua"), // the production server
            Some("fs.tax.gov.ua"),
            Some("cabinet.tax.gov.ua.example"),
            Some("x.cabinet.tax.gov.ua"),
            Some("cabinet.tax.gov.ua."),
            Some(""),
            None,
        ] {
            assert!(!name_is_in_scope(other), "{other:?}");
        }
    }

    #[test]
    fn listen_must_be_loopback() {
        assert!(loopback_address("--listen", "127.0.0.1:9443").is_ok());
        assert!(loopback_address("--listen", "[::1]:9443").is_ok());
        assert!(loopback_address("--listen-web", "127.0.0.1:443").is_ok());
        for (bad, why) in [
            ("0.0.0.0:9443", "loopback"),
            ("192.168.1.10:9443", "loopback"),
            ("localhost:9443", "expected IP:PORT"),
        ] {
            assert!(
                loopback_address("--listen", bad).unwrap_err().contains(why),
                "{bad}"
            );
        }
    }

    #[test]
    fn trust_store_overrides_are_refused() {
        assert!(refuse_trust_overrides(|_| None).is_ok());
        for name in TRUST_OVERRIDES {
            let refusal = refuse_trust_overrides(|asked| {
                (asked == name).then_some(std::ffi::OsString::from("x"))
            })
            .unwrap_err();
            assert!(refusal.starts_with(name), "{refusal}");
        }
    }
}
