//! A TLS bridge for the developer's stand: lets a client program that speaks at most TLS 1.2
//! reach the tax service's TEST server, which accepts TLS 1.3 only.
//!
//! A `hosts` line sends the test server's name to `127.0.0.1`, where the bridge listens. For
//! every connection it looks at the client's first TLS record — the ClientHello — WITHOUT taking
//! it off the socket ([`hello`]), and decides ([`bridge::route_for`]):
//!
//! * the client offers TLS 1.3 → **pass**: a TCP connection to the real server, bytes piped
//!   both ways unchanged. The bridge never sees inside; the client checks the REAL server's
//!   certificate. This is the gateway's path.
//! * anything else → **bridge**: a TLS 1.3 connection to the real server first, its certificate
//!   verified for the name against this computer's trust store (never skipped), offering the
//!   client's application protocols (ALPN); then TLS 1.2 towards the client with the bridge's
//!   own certificate ([`certs`]) and the protocol the server chose; then the decrypted bytes
//!   piped both ways unchanged (no HTTP/2 parsing).
//! * on the second listener, 443 (the web cabinet, for a browser on this computer): **pass**
//!   only, whatever the client offers.
//!
//! The scope is fixed in code ([`scope`]): the upstream is the constant name
//! `cabinet.tax.gov.ua`, ports 9443 and 443; a ClientHello naming anything else (or nothing) is
//! refused before any upstream connection. No flag, config key or environment variable changes
//! that. The name is resolved when a connection needs it, by DNS without the hosts file on
//! Windows, and an address of this computer is never used ([`resolve`]). The only other
//! upstream the code can reach is the loopback stub of the tests, through a constructor that
//! exists in test builds only.
//!
//! While it runs the bridge may keep two files that are not its own ([`keep`]): its CA in
//! another program's PEM file of trusted roots ([`trust`]) and the hosts line ([`hosts`]),
//! both changed in place, checked and undone on any mismatch ([`edit`]), and taken out again at
//! stop. As a Windows service: [`service`] (plain parts) and `windows::service`.
//!
//! Modules: [`bridge`] (listeners, connections, the two legs), [`hello`] (the ClientHello),
//! [`scope`] (the name, the ports, address checks, the upstream), [`resolve`], [`certs`]
//! (`init`, loading the server identity), [`keep`], [`trust`], [`hosts`], [`edit`], [`cli`],
//! [`service`], [`log`], [`clock`].

pub mod bridge;
pub mod certs;
pub mod cli;
pub mod clock;
pub mod edit;
pub mod hello;
pub mod hosts;
pub mod intent;
pub mod keep;
pub mod log;
pub mod resolve;
pub mod scope;
pub mod service;
pub mod state;
pub mod trust;
#[cfg(windows)]
pub mod windows;

#[cfg(test)]
mod tests;
