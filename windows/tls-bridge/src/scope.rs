//! The hard scope: the tax service's TEST server and nothing else. The name and the port are
//! constants; there is no flag, config key or environment variable for either. The production
//! server (another name) is refused by construction: a ClientHello must name the test server,
//! and the upstream leg connects to the test server's address and checks its certificate for
//! the test server's name.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;

use rustls::RootCertStore;

/// The tax service's TEST server — the only upstream.
pub const UPSTREAM_NAME: &str = "cabinet.tax.gov.ua";
pub const UPSTREAM_PORT: u16 = 9443;
/// Where the clients connect once `hosts` sends the test server's name to this computer.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:9443";
/// Environment variables with which the trust-store loader would read roots from a file or a
/// folder instead of the computer's store. Refused at start: the upstream leg trusts this
/// computer's store, nothing else.
pub const TRUST_OVERRIDES: [&str; 2] = ["SSL_CERT_FILE", "SSL_CERT_DIR"];

/// Is the name a ClientHello asked for (SNI) the test server? No name at all is not.
pub fn name_is_in_scope(server_name: Option<&str>) -> bool {
    server_name.is_some_and(|name| name.eq_ignore_ascii_case(UPSTREAM_NAME))
}

/// `--listen`: a literal `IP:PORT` on a loopback address, nothing else — the bridge must not be
/// reachable from another computer (as windows/link-relay).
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

/// A loopback address, the unspecified address (which reaches this computer too), or either
/// written as an IPv4-mapped IPv6 address.
pub fn is_loopback_like(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
    }
}

/// The test server's addresses, resolved ONCE, now — before the `hosts` line sends the name to
/// this computer (the approach of windows/link-relay).
pub fn resolve_upstream() -> Result<Vec<SocketAddr>, String> {
    let addresses: Vec<SocketAddr> = (UPSTREAM_NAME, UPSTREAM_PORT)
        .to_socket_addrs()
        .map_err(|e| format!("{UPSTREAM_NAME}: cannot resolve: {e}"))?
        .collect();
    not_this_computer(addresses)
}

/// Refused when any address reaches this computer: the `hosts` file already sends the name
/// here and the bridge would connect to itself.
pub fn not_this_computer(addresses: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, String> {
    if addresses.is_empty() {
        return Err(format!("{UPSTREAM_NAME} resolves to no address"));
    }
    if let Some(local) = addresses.iter().find(|a| is_loopback_like(a.ip())) {
        return Err(format!(
            "{UPSTREAM_NAME} resolves to {local}, an address of THIS computer: the hosts file \
             already sends the name here and the bridge would connect to itself. Take the hosts \
             line out (relay-hosts-off.cmd), start the bridge, then put it back \
             (relay-hosts-on.cmd)"
        ));
    }
    Ok(addresses)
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
/// it, [`Upstream::real`]: the constant name, resolved now, and this computer's trust store.
pub struct Upstream {
    addresses: Vec<SocketAddr>,
    roots: Arc<RootCertStore>,
}

impl Upstream {
    /// The test server: [`UPSTREAM_NAME`]:[`UPSTREAM_PORT`] resolved once, now (refused if it
    /// resolves to this computer), and the roots of this computer's trust store (refused if
    /// none, or if [`TRUST_OVERRIDES`] would replace them).
    pub fn real() -> Result<Self, String> {
        refuse_trust_overrides(std::env::var_os)?;
        let addresses = resolve_upstream()?;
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
            addresses,
            roots: Arc::new(roots),
        })
    }

    /// The loopback stub of the tests: its address and its test CA. Test builds only — the
    /// shipped program cannot point the bridge anywhere else.
    #[cfg(test)]
    pub(crate) fn for_tests(addresses: Vec<SocketAddr>, roots: RootCertStore) -> Self {
        Self {
            addresses,
            roots: Arc::new(roots),
        }
    }

    pub fn addresses(&self) -> &[SocketAddr] {
        &self.addresses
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
    fn an_upstream_on_this_computer_is_refused() {
        for local in [
            "127.0.0.1:9443",
            "[::1]:9443",
            "0.0.0.0:9443",
            "[::ffff:127.0.0.1]:9443",
        ] {
            let address: SocketAddr = local.parse().unwrap();
            let refusal =
                not_this_computer(vec!["192.0.2.7:9443".parse().unwrap(), address]).unwrap_err();
            assert!(refusal.contains("THIS computer"), "{local}: {refusal}");
        }
        assert!(not_this_computer(Vec::new()).is_err());
        let remote: SocketAddr = "192.0.2.7:9443".parse().unwrap();
        assert_eq!(not_this_computer(vec![remote]).unwrap(), [remote]);
    }

    #[test]
    fn listen_must_be_loopback() {
        assert!(loopback_address("--listen", "127.0.0.1:9443").is_ok());
        assert!(loopback_address("--listen", "[::1]:9443").is_ok());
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
