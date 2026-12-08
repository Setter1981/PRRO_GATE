//! Test or production: a register and the DPS address it talks to must be of one kind.
//!
//! Every register carries its own mode (`fiscal_number_config.fiscal_mode`). Nothing tied
//! that to an address: a register set up as a TEST one could be pointed at the production
//! server and fiscalize for real, and a production register could be pointed at the demo
//! server and drift from its real numbering. This is the tie, decided once at start-up,
//! before anything is sent.
//!
//! Since 2026-12-08 the address is chosen PER REGISTER ([`route`]): a production register
//! talks to `[supervisor.dps].endpoint`, a test one to a test address — so a test register
//! can live beside production registers in one gateway (the operator's requirement), and
//! what cannot happen is unchanged: a test document reaching a production server, or a
//! production one the demo server. [`check`] is the judgement for one address and the
//! registers bound to it.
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
//! The demo and the production register stay two different registers (different fiscal
//! numbers, each with its own mode); they may now share a gateway and its database.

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
    #[error(
        "the address for TEST registers, {endpoint}, is not a test one (the demo server \
         {DEMO_HOST}:{DEMO_PORT} or a local address) — refusing to start: test documents \
         could reach the production server"
    )]
    TestEndpointNotTest { endpoint: String },
}

/// The demo server's address.
pub fn demo_endpoint() -> String {
    format!("https://{DEMO_HOST}:{DEMO_PORT}")
}

/// Which address the registers talk to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routing {
    /// The address of the TEST registers when it is not the main endpoint, and the
    /// registers that use it. `None` — every register talks to the main endpoint.
    pub test_route: Option<(String, Vec<String>)>,
}

/// Decide, register by register, which address it talks to.
///
/// A PRODUCTION register talks to the main `endpoint`, which must not be a test one. A TEST
/// register talks to `test_endpoint` when one is configured (it must be a test one); else
/// to the main endpoint when that is itself a test one (a test-only gateway, as before);
/// else to the tax service's demo server — so a test register can live beside production
/// registers in one gateway, and its documents still cannot reach the production server.
pub fn route<I>(
    registers: I,
    endpoint: &str,
    test_endpoint: Option<&str>,
) -> Result<Routing, EnvironmentError>
where
    I: IntoIterator<Item = (String, FiscalMode)>,
{
    let main_kind = endpoint_kind(endpoint)?;
    let explicit = test_endpoint.map(str::trim).filter(|t| !t.is_empty());
    if let Some(explicit) = explicit {
        if endpoint_kind(explicit)? != EndpointKind::Test {
            return Err(EnvironmentError::TestEndpointNotTest {
                endpoint: explicit.to_string(),
            });
        }
    }
    let (test, production): (Vec<_>, Vec<_>) = registers
        .into_iter()
        .partition(|(_, mode)| *mode == FiscalMode::Test);
    check(production, endpoint)?;

    let for_tests = match explicit {
        Some(explicit) => explicit.to_string(),
        None if main_kind == EndpointKind::Test => endpoint.trim().to_string(),
        None => demo_endpoint(),
    };
    let test_registers: Vec<String> = test
        .into_iter()
        .map(|(fiscal_number, _)| fiscal_number)
        .collect();
    let separate = for_tests != endpoint.trim();
    Ok(Routing {
        test_route: (separate && !test_registers.is_empty()).then_some((for_tests, test_registers)),
    })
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
