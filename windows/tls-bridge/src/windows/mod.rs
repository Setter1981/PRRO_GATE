//! What only Windows has: DNS without the hosts file ([`dns`]) and the service manager
//! ([`service`]). The only modules of the crate that may use `unsafe` (FFI calls into
//! `dnsapi.dll` and `advapi32.dll` through `windows-sys`), each call with its SAFETY note.

pub mod dns;
pub mod service;
