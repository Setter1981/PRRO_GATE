//! `POST /v1/pulse` and `POST /v1/reports`.
//!
//! Order of checks — cheapest first, nothing written before the last one:
//! per-address rate (429) → free-disk guard (503) → declared size (413) → body read with a cap
//! and a timeout (413 / 408) → gunzip with a cap (413 / 415 / 400) → JSON + schema (400) →
//! under the write lock: database cap (evict raw / cases, else 503) → key + secret (401) →
//! a new installation without a key: its card or the list, and an answer about admission alone
//! ([`crate::admission`]: 202 waiting, 200 admitted, 403 refused, 429) — the request ends here,
//! nothing of its body is stored → the card of an admitted one: 200 admitted → a repeat (200,
//! nothing written — a report numbered not above the last accepted one whose period ends later
//! is no repeat: the gateway's database was restored, [`store::arrival`]) →
//! the installation's daily quota (429) → one transaction. The answer to an admitted gateway is
//! only ever an [`Advice`] ([`advice`]). The header [`crate::admission::Understands::Card`] on
//! the reports' path says that the body is an [`AdmissionCard`]: read as nothing else, and a
//! field it does not know (all of a report's own) is 400. A refused report is logged with its
//! reason, its number and the install id's first 8 characters.

use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use prro_telemetry_contract::{
    Admission, AdmissionAnswer, AdmissionCard, AdmissionCardRegister, Advice, Pulse, Report,
    ENROLLMENT_HEADER, SCHEMA_VERSION,
};
use serde::de::DeserializeOwned;

use crate::admission::{self, Seen, Understands, Verdict};
use crate::auth::{authenticate, bearer, valid_install_id, Identity};
use crate::gzip::{gunzip_stored, GzError};
use crate::limits::{client_ip, disk_ok, ip_allowed, make_room, take_daily_quota};
use crate::state::{AppState, Shared};
use crate::store;

#[derive(Debug, PartialEq, Eq)]
pub enum Refuse {
    BadRequest(&'static str),
    Unauthorized,
    TooLarge,
    Timeout,
    Unsupported,
    TooMany,
    Later,
    Internal,
}

impl Refuse {
    /// The status and the reason, as answered.
    pub fn status_and_reason(&self) -> (StatusCode, &'static str) {
        match self {
            Refuse::BadRequest(why) => (StatusCode::BAD_REQUEST, why),
            Refuse::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Refuse::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "too large"),
            Refuse::Timeout => (StatusCode::REQUEST_TIMEOUT, "timeout"),
            Refuse::Unsupported => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "stored gzip blocks only",
            ),
            Refuse::TooMany => (StatusCode::TOO_MANY_REQUESTS, "later"),
            Refuse::Later => (StatusCode::SERVICE_UNAVAILABLE, "later"),
            Refuse::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "error"),
        }
    }
}

/// What a request was, as far as it had been read when it was refused — for the log line that
/// says why: a gateway retries a refused report, and one refused for itself is set aside after
/// three answers, so the reason must be findable here.
#[derive(Debug, Default)]
struct Known {
    /// The install id's first 8 characters.
    install: Option<String>,
    seq: Option<u64>,
    /// The JSON reader's own words, when the body did not read as a report.
    detail: Option<String>,
}

fn log_refused_report(r: &Refuse, k: &Known) {
    let (status, why) = r.status_and_reason();
    tracing::warn!(
        status = status.as_u16(),
        why,
        seq = k.seq,
        install = k.install.as_deref().unwrap_or("?"),
        detail = k.detail.as_deref().unwrap_or(""),
        "report refused"
    );
}

/// The envelope's `install_id` (first 8 characters) and `seq` of a body that is JSON but not a
/// report this collector reads.
fn envelope_of(json: &[u8], k: &mut Known) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(json) else {
        return;
    };
    k.seq = v.get("seq").and_then(serde_json::Value::as_u64);
    k.install = v
        .get("install_id")
        .and_then(serde_json::Value::as_str)
        .map(crate::names::short_id);
}

impl IntoResponse for Refuse {
    fn into_response(self) -> Response {
        let (code, text) = self.status_and_reason();
        let mut resp = (code, text).into_response();
        if matches!(
            code,
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
        ) {
            resp.headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from_static("600"));
        }
        resp
    }
}

fn internal(e: impl std::fmt::Display) -> Refuse {
    tracing::error!(error = %e, "ingest failed");
    Refuse::Internal
}

/// How an accepted request is answered.
enum Taken {
    /// Delivered by this admitted, authenticated installation: the [`advice`] for it.
    Ordinary(String),
    /// NOT a delivery: nothing of the request was stored but, at most, the card.
    Admission(Admission),
}

async fn answer(st: &AppState, taken: Taken) -> Response {
    match taken {
        Taken::Ordinary(install_id) => Json(advice(st, &install_id).await).into_response(),
        Taken::Admission(admission) => admission_answer(admission),
    }
}

/// The answer about admission: `admission` alone, by its own type — whatever the advice
/// carries, an installation that is not admitted gets none of it.
fn admission_answer(admission: Admission) -> Response {
    let status = match admission {
        Admission::Waiting => StatusCode::ACCEPTED,
        Admission::Refused => StatusCode::FORBIDDEN,
        Admission::Admitted | Admission::Unknown => StatusCode::OK,
    };
    (status, Json(AdmissionAnswer { admission })).into_response()
}

/// The only body an admitted gateway ever gets from us — to a report, a repeated one included, and
/// to a pulse (to a card: [`admission_answer`]): the configured advice, the more frequent reports
/// asked of this installation while they last, the update channel wished for it until a report
/// shows it, and its registers to send offline or to end that for, until a report says it is
/// done. A wish that cannot be read is left out: what arrived is stored, and the next answer
/// carries it again.
async fn advice(st: &AppState, install_id: &str) -> Advice {
    let report_faster = crate::pace::wish(&st.pool, install_id, st.now())
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "the report pace cannot be read");
            None
        });
    let update_channel = crate::channel::wish(&st.pool, install_id)
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "the wished update channel cannot be read");
            None
        });
    let (forced_offline, return_online) =
        crate::forced_offline::wishes(&st.pool, install_id, st.now())
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "the offline wishes cannot be read");
                (Vec::new(), Vec::new())
            });
    Advice {
        latest_version: st.cfg.advice.latest_version.clone(),
        notice: st.cfg.advice.notice.clone(),
        report_faster,
        update_channel,
        forced_offline,
        return_online,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pulse,
    Report,
    /// On the reports' path, by its header.
    Card,
}

pub async fn pulse(
    State(st): State<Shared>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let mut known = Known::default();
    match handle(&st, peer, &headers, body, Kind::Pulse, &mut known).await {
        Ok(taken) => answer(&st, taken).await,
        Err(r) => r.into_response(),
    }
}

pub async fn report(
    State(st): State<Shared>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let mut known = Known::default();
    let kind = match Understands::of(&headers) {
        Understands::Card => Kind::Card,
        Understands::No | Understands::Yes => Kind::Report,
    };
    match handle(&st, peer, &headers, body, kind, &mut known).await {
        Ok(taken) => answer(&st, taken).await,
        Err(r) => {
            log_refused_report(&r, &known);
            r.into_response()
        }
    }
}

async fn read_capped(body: Body, cap: usize, timeout: Duration) -> Result<Vec<u8>, Refuse> {
    match tokio::time::timeout(timeout, axum::body::to_bytes(body, cap)).await {
        Err(_) => Err(Refuse::Timeout),
        Ok(Err(_)) => Err(Refuse::TooLarge),
        Ok(Ok(b)) => Ok(b.to_vec()),
    }
}

fn parse<T: DeserializeOwned>(json: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(json)
}

fn schema_ok(v: u32) -> bool {
    v == SCHEMA_VERSION || (SCHEMA_VERSION > 1 && v == SCHEMA_VERSION - 1)
}

/// Take a pulse, a report or a card in; how it is to be answered.
async fn handle(
    st: &AppState,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: &HeaderMap,
    body: Body,
    kind: Kind,
    known: &mut Known,
) -> Result<Taken, Refuse> {
    let l = &st.cfg.limits;
    let address = client_ip(st, peer.map(|c| c.0), headers);
    if !ip_allowed(st, address) {
        return Err(Refuse::TooMany);
    }
    if !disk_ok(st) {
        return Err(Refuse::Later);
    }
    let (wire_cap, inflated_cap) = match kind {
        Kind::Pulse => (l.max_pulse_bytes, l.max_pulse_bytes),
        Kind::Report | Kind::Card => (l.max_report_wire_bytes, l.max_report_inflated_bytes),
    };
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > wire_cap as u64) {
        return Err(Refuse::TooLarge);
    }
    let timeout = Duration::from_secs(l.request_timeout_seconds.max(1));
    let wire = read_capped(body, wire_cap, timeout).await?;
    let gzipped = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("gzip"));
    let json = if gzipped {
        gunzip_stored(&wire, inflated_cap).map_err(|e| match e {
            GzError::TooLarge => Refuse::TooLarge,
            GzError::Unsupported => Refuse::Unsupported,
            GzError::Corrupt => Refuse::BadRequest("bad gzip"),
        })?
    } else {
        wire.clone()
    };
    let (read, why) = match kind {
        Kind::Pulse => (parse(&json).map(Parsed::Pulse), "bad json"),
        Kind::Report => (
            parse(&json).map(|r| Parsed::Report(Box::new(r))),
            "bad json",
        ),
        Kind::Card => (parse(&json).map(Parsed::Card), "not an admission card"),
    };
    let parsed = read.map_err(|e| {
        envelope_of(&json, known);
        known.detail = Some(e.to_string().chars().take(300).collect());
        Refuse::BadRequest(why)
    })?;
    let (install_id, schema) = match &parsed {
        Parsed::Pulse(p) => (p.install_id.clone(), p.schema_version),
        Parsed::Report(r) => (r.install_id.clone(), r.schema_version),
        Parsed::Card(c) => (c.install_id.clone(), c.schema_version),
    };
    known.install = Some(crate::names::short_id(&install_id));
    if let Parsed::Report(r) = &parsed {
        known.seq = Some(r.seq);
    }
    if !schema_ok(schema) {
        return Err(Refuse::BadRequest("schema version"));
    }
    if !valid_install_id(&install_id) {
        return Err(Refuse::BadRequest("install id"));
    }
    let secret = bearer(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    );
    let key = headers.get(ENROLLMENT_HEADER).and_then(|v| v.to_str().ok());

    let _w = st.write_lock.lock().await;
    if !make_room(st).await.map_err(internal)? {
        return Err(Refuse::Later);
    }
    let now = st.now();
    let mut tx = st.pool.begin().await.map_err(internal)?;
    let identity = authenticate(&mut tx, &install_id, secret, key)
        .await
        .map_err(internal)?
        .ok_or(Refuse::Unauthorized)?;
    if let Identity::Stranger { secret_sha256 } = &identity {
        if Understands::of(headers) == Understands::No {
            // An older gateway would take a 202 for a delivery.
            return Err(Refuse::Unauthorized);
        }
        let verdict = admission::stranger(
            &mut tx,
            st,
            &install_id,
            secret_sha256,
            parsed.seen(),
            address,
            now,
        )
        .await
        .map_err(internal)?;
        let admission = match verdict {
            Verdict::Waiting => Admission::Waiting,
            Verdict::Admitted => Admission::Admitted,
            Verdict::Refused => Admission::Refused,
            Verdict::Later => return Err(Refuse::TooMany),
            Verdict::TooManyRegisters => return Err(Refuse::BadRequest("too many registers")),
        };
        tx.commit().await.map_err(internal)?;
        return Ok(Taken::Admission(admission));
    }
    if kind == Kind::Card {
        // Sent to learn whether it is admitted: it is.
        store::ensure_installation(&mut tx, st, &install_id, &identity, now)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        return Ok(Taken::Admission(Admission::Admitted));
    }
    let mut arrival = store::Arrival::New;
    if let Parsed::Report(r) = &parsed {
        if identity == Identity::Known {
            let (last_seq, last_period_to) = store::last_report(&mut tx, &install_id)
                .await
                .map_err(internal)?;
            let seen = store::report_seen(&mut tx, &install_id, r.seq)
                .await
                .map_err(internal)?;
            arrival = store::arrival(
                r.seq,
                &r.period.to,
                last_seq,
                last_period_to.as_deref(),
                seen,
            );
            if arrival == store::Arrival::Repeat {
                return Ok(Taken::Ordinary(install_id)); // a repeat: delivered before, nothing to write
            }
        }
    }
    if !take_daily_quota(
        &mut tx,
        &install_id,
        &crate::util::day(now),
        wire.len() as u64,
        l.install_daily_bytes,
    )
    .await
    .map_err(internal)?
    {
        return Err(Refuse::TooMany);
    }
    store::ensure_installation(&mut tx, st, &install_id, &identity, now)
        .await
        .map_err(internal)?;
    match &parsed {
        Parsed::Pulse(p) => store::apply_pulse(&mut tx, p, now)
            .await
            .map_err(internal)?,
        Parsed::Report(r) => {
            store::apply_arrived_report(&mut tx, st, r, &json, wire.len(), now, arrival)
                .await
                .map_err(internal)?
        }
        Parsed::Card(_) => {} // answered above
    }
    tx.commit().await.map_err(internal)?;
    Ok(Taken::Ordinary(install_id))
}

enum Parsed {
    Pulse(Pulse),
    Report(Box<Report>),
    Card(AdmissionCard),
}

impl Parsed {
    /// All that admission looks at.
    fn seen(&self) -> Seen<'_> {
        match self {
            Parsed::Pulse(p) => Seen {
                version: &p.version,
                platform: p.target.as_deref(),
                registers: None,
            },
            Parsed::Report(r) => Seen {
                version: &r.gateway.version,
                platform: r.gateway.target.as_deref(),
                registers: Some(
                    r.registers
                        .iter()
                        .map(AdmissionCardRegister::from)
                        .collect(),
                ),
            },
            Parsed::Card(c) => Seen {
                version: &c.version,
                platform: c.target.as_deref(),
                registers: Some(c.registers.clone()),
            },
        }
    }
}
