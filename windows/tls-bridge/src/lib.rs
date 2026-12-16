//! A TLS bridge for the developer's stand: lets a client program that speaks at most TLS 1.2
//! reach the tax service's TEST server, which accepts TLS 1.3 only.
//!
//! A `hosts` line sends the test server's name to `127.0.0.1`, where the bridge listens. For
//! every connection it looks at the client's first TLS record — the ClientHello — WITHOUT taking
//! it off the socket ([`hello`]), and decides ([`bridge::route`]):
//!
//! * the client offers TLS 1.3 → **pass**: a TCP connection to the real server, bytes piped
//!   both ways unchanged. The bridge never sees inside; the client checks the REAL server's
//!   certificate. This is the gateway's path.
//! * anything else → **bridge**: a TLS 1.3 connection to the real server first, its certificate
//!   verified for the name against this computer's trust store (never skipped), offering the
//!   client's application protocols (ALPN); then TLS 1.2 towards the client with the bridge's
//!   own certificate ([`certs`]) and the protocol the server chose; then the decrypted bytes
//!   piped both ways unchanged (no HTTP/2 parsing).
//!
//! The scope is fixed in code ([`scope`]): the upstream is the constant name
//! `cabinet.tax.gov.ua`, port 9443; a ClientHello naming anything else (or nothing) is refused
//! before any upstream connection. No flag, config key or environment variable changes that.
//! The only other upstream the code can reach is the loopback stub of the tests, through a
//! constructor that exists in test builds only.
//!
//! Modules: [`bridge`] (listener, connections, the two legs), [`hello`] (the ClientHello),
//! [`scope`] (the name, the port, address checks, the upstream), [`certs`] (`init`, loading the
//! server identity), [`log`], [`clock`].

pub mod bridge;
pub mod certs;
pub mod clock;
pub mod hello;
pub mod log;
pub mod scope;

#[cfg(test)]
mod tests;
