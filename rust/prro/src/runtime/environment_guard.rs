//! Test or production: a gateway's registers and its DPS endpoint must be of one kind.
//!
//! One gateway talks to ONE DPS endpoint (`[supervisor.dps].endpoint`), while every register
//! carries its own mode (`fiscal_number_config.fiscal_mode`). Nothing tied the two together:
//! a register set up as a TEST one could be pointed at the production server and fiscalize
//! for real, and a production register could be pointed at the demo server and drift from
//! its real numbering. This is the tie, checked once at start-up, before anything is sent.
//!
//! The rule is written around what is KNOWN — the test side:
//!
//! * a **test endpoint** is the tax service's demo server (`cabinet.tax.gov.ua:9443`) or a
//!   loopback address (a simulator on the same machine);
//! * a **test register** may work with a test endpoint only — any other address might be
//!   production, so it is refused;
//! * a **production register** may not work with a test endpoint.
//!
//! The production address itself is deliberately not pinned here.
//!
//! It follows that one database holds registers of ONE kind — the operator's rule that the
//! demo and the production register are two different registers kept apart.

use std::net::IpAddr;

use thiserror::Error;
use tonic::transport::Uri;

use crate::db::models::enums::FiscalMode;

/// The tax service's demo (test) fiscal server.
pub const DEMO_HOST: &str = "cabinet.tax.gov.ua";
pub const DEMO_PORT: u16 = 9443;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// The demo server or a loopback simulator.
    Test,
    /// Anything else — possibly production.
    NotTest,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EnvironmentError {
    // Worded like the channel's own refusal of the same input ("invalid endpoint URI"), which
    // this check now pre-empts.
    #[error("invalid endpoint URI: the DPS endpoint {endpoint:?} cannot be read as an address")]
    UnreadableEndpoint { endpoint: String },
    #[error(
        "register {fiscal_number} is a TEST register, but the DPS endpoint {endpoint} is not a \
         test one (the demo server {DEMO_HOST}:{DEMO_PORT} or a local address) — refusing to \
         start: its documents could reach the production server"
    )]
    TestRegisterOnOtherEndpoint {
        fiscal_number: String,
        endpoint: String,
    },
    #[error(
        "register {fiscal_number} is a PRODUCTION register, but the DPS endpoint {endpoint} is \
         a test one — refusing to start: its documents would go to the demo server"
    )]
    ProductionRegisterOnTestEndpoint {
        fiscal_number: String,
        endpoint: String,
    },
}

/// Which kind of server `endpoint` is.
pub fn endpoint_kind(endpoint: &str) -> Result<EndpointKind, EnvironmentError> {
    let unreadable = || EnvironmentError::UnreadableEndpoint {
        endpoint: endpoint.to_string(),
    };
    let uri: Uri = endpoint.trim().parse().map_err(|_| unreadable())?;
    let host = uri.host().ok_or_else(unreadable)?;
    // An IPv6 literal comes back in its brackets.
    let bare = host.trim_start_matches('[').trim_end_matches(']');

    let loopback = bare.eq_ignore_ascii_case("localhost")
        || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    // The demo server is its host AND its port, written out: the same host on its default
    // port is a different server.
    let demo = bare.eq_ignore_ascii_case(DEMO_HOST) && uri.port_u16() == Some(DEMO_PORT);
    Ok(if loopback || demo {
        EndpointKind::Test
    } else {
        EndpointKind::NotTest
    })
}

/// Check every register against the endpoint. `Ok` carries the endpoint's kind.
pub fn check<I>(registers: I, endpoint: &str) -> Result<EndpointKind, EnvironmentError>
where
    I: IntoIterator<Item = (String, FiscalMode)>,
{
    let kind = endpoint_kind(endpoint)?;
    for (fiscal_number, mode) in registers {
        match (mode, kind) {
            (FiscalMode::Test, EndpointKind::Test) | (FiscalMode::Prod, EndpointKind::NotTest) => {}
            (FiscalMode::Test, EndpointKind::NotTest) => {
                return Err(EnvironmentError::TestRegisterOnOtherEndpoint {
                    fiscal_number,
                    endpoint: endpoint.to_string(),
                })
            }
            (FiscalMode::Prod, EndpointKind::Test) => {
                return Err(EnvironmentError::ProductionRegisterOnTestEndpoint {
                    fiscal_number,
                    endpoint: endpoint.to_string(),
                })
            }
        }
    }
    Ok(kind)
}
