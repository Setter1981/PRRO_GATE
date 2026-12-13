//! Checks of the addresses `run` is given, before anything starts.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

/// Where the gateway connects once `hosts` sends the tax service's name to this computer.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:9443";
/// Where `ctl` talks to the relay.
pub const DEFAULT_CONTROL: &str = "127.0.0.1:9444";

/// `--listen` / `--control`: a literal `IP:PORT` on a loopback address, nothing else — the
/// relay must not be reachable from another computer.
pub fn loopback_address(flag: &str, text: &str) -> Result<SocketAddr, String> {
    let address: SocketAddr = text
        .parse()
        .map_err(|_| format!("{flag} {text}: expected IP:PORT, e.g. 127.0.0.1:9443"))?;
    if !address.ip().is_loopback() {
        return Err(format!(
            "{flag} {text}: must be a loopback address (127.x.x.x or ::1); the relay may be \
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

/// `--upstream HOST:PORT` (or a literal `IP:PORT`), resolved ONCE, now. Refused when any
/// address it resolves to reaches this computer: `hosts` already sends the name to the relay,
/// which would then connect to itself. `allow_loopback` lifts that refusal (tests, with a
/// fake server on loopback).
pub fn resolve_upstream(text: &str, allow_loopback: bool) -> Result<Vec<SocketAddr>, String> {
    let shape_ok = text.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty() && port.parse::<u16>().is_ok_and(|port| port > 0)
    });
    if !shape_ok {
        return Err(format!(
            "--upstream {text}: expected HOST:PORT, e.g. cabinet.tax.gov.ua:9443"
        ));
    }
    let addresses: Vec<SocketAddr> = text
        .to_socket_addrs()
        .map_err(|e| format!("--upstream {text}: cannot resolve: {e}"))?
        .collect();
    if addresses.is_empty() {
        return Err(format!("--upstream {text}: resolves to no address"));
    }
    if !allow_loopback {
        if let Some(local) = addresses.iter().find(|a| is_loopback_like(a.ip())) {
            return Err(format!(
                "--upstream {text} resolves to {local}, an address of THIS computer: the hosts \
                 file already sends the name here and the relay would connect to itself. Take \
                 the hosts line out (relay-hosts-off.cmd), start the relay, then put it back \
                 (relay-hosts-on.cmd)"
            ));
        }
    }
    Ok(addresses)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_like_addresses() {
        for local in [
            "127.0.0.1",
            "127.8.9.10",
            "0.0.0.0",
            "::1",
            "::",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_loopback_like(local.parse().unwrap()), "{local}");
        }
        for remote in [
            "10.0.0.1",
            "93.184.216.34",
            "2001:db8::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_loopback_like(remote.parse().unwrap()), "{remote}");
        }
    }

    #[test]
    fn listen_and_control_must_be_loopback() {
        assert!(loopback_address("--listen", "127.0.0.1:9443").is_ok());
        assert!(loopback_address("--listen", "[::1]:9443").is_ok());
        assert!(loopback_address("--listen", "0.0.0.0:9443")
            .unwrap_err()
            .contains("loopback"));
        assert!(loopback_address("--control", "192.168.1.10:9444")
            .unwrap_err()
            .contains("loopback"));
        assert!(loopback_address("--listen", "localhost:9443")
            .unwrap_err()
            .contains("expected IP:PORT"));
    }

    #[test]
    fn upstream_literals_need_no_dns() {
        assert_eq!(
            resolve_upstream("10.0.0.1:9443", false).unwrap(),
            ["10.0.0.1:9443".parse::<SocketAddr>().unwrap()]
        );
        for local in ["127.0.0.1:9443", "[::1]:9443", "0.0.0.0:9443"] {
            assert!(
                resolve_upstream(local, false)
                    .unwrap_err()
                    .contains("THIS computer"),
                "{local}"
            );
            assert!(resolve_upstream(local, true).is_ok(), "{local}");
        }
        for bad in ["no-port", ":9443", "10.0.0.1:0", "10.0.0.1:x"] {
            assert!(
                resolve_upstream(bad, false)
                    .unwrap_err()
                    .contains("expected HOST:PORT"),
                "{bad}"
            );
        }
    }
}
