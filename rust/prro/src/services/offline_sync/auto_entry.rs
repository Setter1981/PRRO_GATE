//! Automatic entry into OFFLINE when the tax service cannot be reached.
//!
//! Until this module the only way into OFFLINE was the operator's `prro admin go-offline`.
//! A document that met an outage on the wire had already been authorised as "call started":
//! whether it reached the server could not be known, so the register was held (`STOP_MODE`)
//! rather than risk issuing twice — correct for that document, but it meant an outage
//! stopped the register instead of moving it offline.
//!
//! The entry is decided BEFORE a document exists. Ahead of acquiring anything for a request,
//! while the register is `ONLINE`, the write path asks whether a connection to the server
//! can be opened at all. If it cannot — after a few attempts, so a blip is not an outage —
//! and the register is allowed to work offline, it is moved to `OFFLINE` by the same
//! machinery the operator's command uses, and the request is then served as an ordinary
//! offline one. Nothing was signed or sent for it, so nothing can be issued twice.
//!
//! What this is NOT:
//!
//! * not a health check of the tax service — a server that accepts connections but does not
//!   process documents never triggers the entry (operator ruling: an answering-but-broken
//!   server is not answered by going offline automatically);
//! * not a guarantee for the instant after the check: a connection that dies between the
//!   check and the send takes the existing path (the document is held). The check of an
//!   `https` address completes the TLS handshake, so a relay or a login page that accepts TCP
//!   and closes it is an outage here, not a connection;
//! * not the way back — the return to `ONLINE` is `return_online_probe`, unchanged.
//!
//! The register must be allowed offline at the moment of entry: its shift is open, offline
//! work is enabled for it, it has the offline codes the document that asks needs, and its monthly
//! offline limit is not used up. Otherwise it stays `ONLINE` and the request is refused as "the tax service
//! cannot be reached" — before anything is minted.
//!
//! A second cause beside the outage, off by default (`[offline] auto_enter_on_not_registered`): the
//! tax service answers, but says the register is not registered. The same rules, by the same door
//! ([`enter`]) and no connection attempts; a register that may not work offline then answers as any
//! online register under that suspicion.

use std::time::Duration;

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::db::models::enums::{DocType, NodeMode, Severity, ShiftState};
use crate::db::repositories::{audit_log, fiscal_number_config, node_state, offline_sessions};
use crate::services::offline_sync::drain_interrupt;
use crate::services::time_budget::{self, Clock, EnforcementToggles};
use crate::services::write_path::inline::codes_the_next_offline_document_needs;

/// Can a connection to the tax service be opened?
#[async_trait]
pub trait DpsReachability: Send + Sync {
    async fn reachable(&self, timeout: Duration) -> bool;
}

/// The production answer: a connection to the endpoint's host and port. For an `https` endpoint
/// (every real tax-service address) the connection counts only once the TLS handshake has
/// completed, made exactly as the gRPC channel makes it (`grpc::connection_opens`: the same
/// name, the same roots; no request is sent): something that accepts TCP and then closes it or
/// does not answer TLS — a link relay, a Wi-Fi login page, a proxy — is NOT the tax service, and
/// a send through it would fail before a byte of the document left (rehearsal 2026-12-14). A
/// plain `http` endpoint (in-process test servers only) is probed with a TCP connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpReachability {
    host: String,
    port: u16,
    /// The endpoint as configured (trimmed), for the TLS handshake of an `https` one.
    endpoint: String,
    tls: bool,
}

impl TcpReachability {
    /// From the configured endpoint (`https://host:port`); `None` when it has no host.
    pub fn for_endpoint(endpoint: &str) -> Option<Self> {
        let uri: tonic::transport::Uri = endpoint.trim().parse().ok()?;
        let host = uri
            .host()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
            Some("http") => 80,
            _ => 443,
        });
        let tls = uri.scheme_str() == Some("https");
        Some(Self {
            host,
            port,
            endpoint: endpoint.trim().to_string(),
            tls,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

#[async_trait]
impl DpsReachability for TcpReachability {
    async fn reachable(&self, timeout: Duration) -> bool {
        crate::db::tx::assert_not_in_with_immediate("dps reachability probe");
        if self.tls {
            return crate::transports::dps::grpc::connection_opens(&self.endpoint, timeout).await;
        }
        matches!(
            tokio::time::timeout(
                timeout,
                tokio::net::TcpStream::connect((self.host.as_str(), self.port)),
            )
            .await,
            Ok(Ok(_))
        )
    }
}

/// The policy and its probe, as the write path carries them. Absent = the automatic entry
/// is off and nothing here runs.
#[derive(Clone, Copy)]
pub struct AutoEntry<'a> {
    pub probe: &'a dyn DpsReachability,
    /// How many times in a row the connection must fail to be an outage (at least 1).
    pub attempts: u32,
    /// How long one attempt may take.
    pub timeout: Duration,
    /// The pause between attempts.
    pub pause: Duration,
}

/// Why a register that could not reach the tax service was not moved offline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotEntered {
    /// The shift is not open: a shift is not opened into an outage automatically.
    ShiftNotOpened,
    /// Offline work is not enabled for this register.
    OfflineNotEnabled,
    /// Fewer unused offline codes than the document that asks needs.
    NoOfflineCodes,
    /// The monthly offline limit is used up.
    MonthLimitReached,
    /// A document of the register is still on its way to the tax service (an in-flight
    /// delivery reservation, the S7-2 fence): the register does not go offline over it.
    DeliveryInFlight,
    /// The tax service said the register is not registered and has not taken it back
    /// (`registration_check::suspicion_stands`): a register stopped over a held document stays
    /// stopped. For an `ONLINE` one it is a reason to go offline ([`Trigger::NotRegistered`]), not a
    /// reason to stay.
    RegistrationNotConfirmed,
}

impl NotEntered {
    pub fn as_str(self) -> &'static str {
        match self {
            NotEntered::ShiftNotOpened => "SHIFT_NOT_OPENED",
            NotEntered::OfflineNotEnabled => "OFFLINE_NOT_ENABLED",
            NotEntered::NoOfflineCodes => "NO_OFFLINE_CODES",
            NotEntered::MonthLimitReached => "MONTH_LIMIT_REACHED",
            NotEntered::DeliveryInFlight => "DELIVERY_IN_FLIGHT",
            NotEntered::RegistrationNotConfirmed => {
                crate::services::deregistered::REGISTRATION_NOT_CONFIRMED
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The register is not `ONLINE`, or the tax service can be reached: nothing to do.
    NotNeeded,
    /// The register was moved to `OFFLINE`; the request goes on as an offline one.
    Entered { offline_session_id: String },
    /// The tax service cannot be reached and the register may not work offline now.
    NotEntered(NotEntered),
    /// The same of a register stopped over a resting online document
    /// (`drain_interrupt::sell_over_online_hold`): the stop stays, and the request is refused by
    /// the write path as on any stopped register.
    StaysStopped,
}

/// The audit `event_type` of an automatic entry — a WARNING (`admin::go_offline_as`): routine
/// recovery nobody has to act on; the operator's `ADMIN_GO_OFFLINE` is CRITICAL.
pub const AUTO_GO_OFFLINE_EVENT: &str = "AUTO_GO_OFFLINE";

/// The audit `event_type` (WARNING) of a register that was cut off and may not work offline now.
pub const NOT_ENTERED_EVENT: &str = "AUTO_GO_OFFLINE_NOT_ENTERED";

/// The reason recorded with an automatic entry (the operator's command records theirs).
pub const AUTO_ENTRY_REASON: &str = "the tax service could not be reached";

/// Check the connection for a register that is `ONLINE` and move it offline on an outage. A
/// register stopped over a resting online document whose answer was lost is asked the same
/// (`drain_interrupt::resting_online_hold`, bd `PRRO_GATE-hdgz`): cut off, it sells offline over
/// that document (`drain_interrupt::sell_over_online_hold`); any other stop is left alone.
///
/// Runs under the caller's per-register lease and outside any write transaction: the probe
/// is network I/O. The move itself is one short transaction (`admin::go_offline_as`).
pub async fn ensure(
    pool: &SqlitePool,
    auto: &AutoEntry<'_>,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
) -> anyhow::Result<Outcome> {
    ensure_for(pool, auto, clock, toggles, fiscal_number, DocType::Sell).await
}

/// [`ensure`] ahead of a document of `doc_type`: how many offline codes the entry asks for is that
/// document's own question ([`enter`]).
pub async fn ensure_for(
    pool: &SqlitePool,
    auto: &AutoEntry<'_>,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
    doc_type: DocType,
) -> anyhow::Result<Outcome> {
    let Some(node) = node_state::get(pool, fiscal_number).await? else {
        return Ok(Outcome::NotNeeded);
    };
    let over_a_hold = match node.mode {
        NodeMode::Online => false,
        NodeMode::StopMode if drain_interrupt::online_hold_rests(pool, fiscal_number).await? => {
            true
        }
        NodeMode::StopMode
        | NodeMode::Offline
        | NodeMode::GoingOffline
        | NodeMode::GoingOnline
        | NodeMode::Blocked
        | NodeMode::CryptoDegraded
        // The tax service no longer holds the register: it sells nowhere, offline included.
        | NodeMode::Deregistered => return Ok(Outcome::NotNeeded),
    };

    // A pause before every attempt but the first.
    let mut pause = Duration::ZERO;
    for _ in 0..auto.attempts.max(1) {
        tokio::time::sleep(pause).await;
        if auto.probe.reachable(auto.timeout).await {
            return Ok(Outcome::NotNeeded);
        }
        pause = auto.pause;
    }

    if over_a_hold {
        // Boxed: this future is part of the write path's (`run_staged`).
        let moved = Box::pin(drain_interrupt::sell_over_online_hold(
            pool,
            clock,
            toggles,
            fiscal_number,
            drain_interrupt::Cause::HeldConnectionDown,
        ))
        .await?;
        return Ok(match moved {
            Ok(entered) => Outcome::Entered {
                offline_session_id: crate::services::write_path::types::hex_encode_lower(
                    entered.offline_session_id.as_bytes(),
                ),
            },
            Err(_) => Outcome::StaysStopped,
        });
    }

    enter(
        pool,
        clock,
        toggles,
        fiscal_number,
        Trigger::Probe {
            attempts: auto.attempts.max(1),
        },
        doc_type,
    )
    .await
}

/// What an entry acts on: how an outage was established, or the other cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// The connection probe failed every one of its attempts.
    Probe { attempts: u32 },
    /// A document's send could not open the connection to the tax service — the transport-minted
    /// `NoResponse{LocalHandshakeFailure}` evidence: not one byte of it was written, and its
    /// document was aborted. The write path serves the same request again offline.
    SendNeverLeft,
    /// No outage: the tax service says the register is not registered
    /// (`registration_check::suspicion_stands`), so nothing can be sent. Only where the config says
    /// so (`[offline] auto_enter_on_not_registered`); asked by the write path, which holds the
    /// lease, before a document exists.
    NotRegistered,
}

/// The reason recorded with an entry under a suspicion about the registration.
pub const NOT_REGISTERED_ENTRY_REASON: &str =
    "the tax service says the register is not registered (registration not confirmed)";

/// The reason recorded with an entry after a send that never left.
pub const NEVER_LEFT_ENTRY_REASON: &str =
    "a send to the tax service could not open the connection (nothing was sent)";

/// What a register goes offline into — whether its shift is judged ([`may_work_offline`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryInto {
    /// A new offline session: the shift must be `OPENED`, a shift is not opened into an outage
    /// automatically.
    NewSession,
    /// Its own offline session, still `OPEN` (a stop was put back over it): the shift is not
    /// judged. It may have been opened or closed offline in that session; each document meets the
    /// write path's own guards.
    ItsOpenSession,
}

/// May `fiscal_number` work offline now — its shift open (for a new session, [`EntryInto`]), offline
/// work enabled for it, at least `codes_needed` unused offline codes, the monthly limit not used up?
/// `None` — it may; else the first reason not to. One question for the automatic entry ([`enter`])
/// and for a register going on offline over a resting online document
/// (`drain_interrupt::sell_over_online_hold`), both by the write path's own count of codes. Reads
/// only, outside any write transaction, under the caller's register lease.
pub(crate) async fn may_work_offline(
    pool: &SqlitePool,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
    entry: EntryInto,
    codes_needed: i64,
) -> anyhow::Result<Option<NotEntered>> {
    let shift_fits = match entry {
        EntryInto::ItsOpenSession => true,
        EntryInto::NewSession => node_state::get(pool, fiscal_number)
            .await?
            .is_some_and(|node| node.shift_state == ShiftState::Opened),
    };
    Ok(if !shift_fits {
        Some(NotEntered::ShiftNotOpened)
    } else if !fiscal_number_config::get(pool, fiscal_number)
        .await?
        .is_some_and(|register| register.offline_enabled)
    {
        Some(NotEntered::OfflineNotEnabled)
    } else if offline_sessions::usable_codes(pool, fiscal_number).await? < codes_needed {
        Some(NotEntered::NoOfflineCodes)
    } else if time_budget::offline_month_used_up(pool, clock, toggles, fiscal_number).await? {
        Some(NotEntered::MonthLimitReached)
    } else {
        None
    })
}

/// What [`Trigger::NotRegistered`] is called in the row of a register that stays online.
const NOT_REGISTERED_TRIGGER: &str = crate::services::deregistered::REGISTRATION_NOT_CONFIRMED;

/// Was this register's stay for `why` already recorded under the suspicion that stands now? One row
/// per suspicion and reason: every refused request would write one otherwise.
async fn said_under_this_suspicion(
    pool: &SqlitePool,
    fiscal_number: &str,
    why: NotEntered,
) -> sqlx::Result<bool> {
    use crate::services::registration_check::READ_REGISTERED_EVENT;
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
           WHERE entity_type = 'fn' AND entity_id = ?1 AND event_type = ?2 \
             AND json_extract(event_payload_json, '$.trigger') = ?3 \
             AND json_extract(event_payload_json, '$.why') = ?4 \
             AND audit_id > COALESCE((SELECT MAX(audit_id) FROM audit_log \
                  WHERE entity_type = 'node_state' AND entity_id = ?1 AND event_type = ?5), 0))",
    )
    .bind(fiscal_number)
    .bind(NOT_ENTERED_EVENT)
    .bind(NOT_REGISTERED_TRIGGER)
    .bind(why.as_str())
    .bind(READ_REGISTERED_EVENT)
    .fetch_one(pool)
    .await
}

/// The register can send nothing (`trigger`): move it OFFLINE if it may work offline now —
/// shift open, offline enabled, the offline codes the document that asks (`doc_type`) needs, the
/// monthly limit not used up, no delivery in flight — by the operator command's own machinery
/// (`admin::go_offline_as`), or say why not (`AUTO_GO_OFFLINE_NOT_ENTERED`). A register that is not
/// `ONLINE` is left alone (`NotNeeded`). Outside any write transaction, under the caller's
/// per-register lease.
///
/// The codes are counted by the write path (`inline::codes_the_next_offline_document_needs`, bd
/// `PRRO_GATE-66oy`): with fewer the register would stand `OFFLINE` and refuse the very document it
/// went there for. A Z needs fewer than a sale, so a cut-off register may still close its shift
/// with codes no sale could use.
pub async fn enter(
    pool: &SqlitePool,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
    trigger: Trigger,
    doc_type: DocType,
) -> anyhow::Result<Outcome> {
    let Some(node) = node_state::get(pool, fiscal_number).await? else {
        return Ok(Outcome::NotNeeded);
    };
    if node.mode != NodeMode::Online {
        return Ok(Outcome::NotNeeded);
    }

    // May this register work offline now?
    let codes_needed = codes_the_next_offline_document_needs(pool, fiscal_number, doc_type).await?;
    let refusal = if let Some(why) = may_work_offline(
        pool,
        clock,
        toggles,
        fiscal_number,
        EntryInto::NewSession,
        codes_needed,
    )
    .await?
    {
        Some(why)
    } else if crate::db::repositories::delivery_reservation::fn_fence_active_pool(
        pool,
        fiscal_number,
    )
    .await?
    {
        // The S7-2 fence's own predicate (one definition, `ACTIVE_FENCE_STATE_PREDICATE`), read
        // under the caller's per-FN lease; `go_offline_inner` re-asks it inside its envelope.
        Some(NotEntered::DeliveryInFlight)
    } else {
        None
    };
    if let Some(why) = refusal {
        let mut payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "why": why.as_str(),
        });
        match trigger {
            Trigger::Probe { attempts } => payload["probe_attempts"] = attempts.into(),
            Trigger::SendNeverLeft => payload["trigger"] = "SEND_NEVER_LEFT".into(),
            Trigger::NotRegistered => {
                if said_under_this_suspicion(pool, fiscal_number, why).await? {
                    return Ok(Outcome::NotEntered(why));
                }
                payload["trigger"] = NOT_REGISTERED_TRIGGER.into();
            }
        }
        let payload = payload.to_string();
        audit_log::append(
            pool,
            "fn",
            fiscal_number,
            NOT_ENTERED_EVENT,
            Severity::Warning,
            None,
            Some(&payload),
        )
        .await?;
        return Ok(Outcome::NotEntered(why));
    }

    let reason = match trigger {
        Trigger::Probe { .. } => AUTO_ENTRY_REASON,
        Trigger::SendNeverLeft => NEVER_LEFT_ENTRY_REASON,
        Trigger::NotRegistered => NOT_REGISTERED_ENTRY_REASON,
    };
    match crate::admin::go_offline_as(pool, fiscal_number, reason, AUTO_GO_OFFLINE_EVENT).await {
        Ok(entered) => Ok(Outcome::Entered {
            offline_session_id: entered.offline_session_id,
        }),
        // The mode changed under us (it is no longer ONLINE): whoever changed it decided.
        Err(crate::admin::AdminError::NotInExpectedMode { .. }) => Ok(Outcome::NotNeeded),
        // The envelope's own fence check (the backstop of the one above).
        Err(crate::admin::AdminError::DeliveryInFlight { .. }) => {
            Ok(Outcome::NotEntered(NotEntered::DeliveryInFlight))
        }
        Err(e) => Err(anyhow::anyhow!(
            "automatic go-offline for {fiscal_number}: {e}"
        )),
    }
}
