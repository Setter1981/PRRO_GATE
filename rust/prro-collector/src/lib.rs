//! The PRRO telemetry collector: receives opt-in reports and pulses from gateways, keeps their
//! aggregates in one SQLite file, shows them on simple pages and alerts to Telegram.
//!
//! It OBSERVES. Its only answer to an admitted gateway is an [`Advice`]: the configured latest
//! version and notice, which the gateway only shows, and the wishes it acts on, within its own
//! limits: more frequent reports for a while ([`pace`]), another update channel ([`channel`]),
//! and a register sent offline for a term ([`forced_offline`]). A new installation without an
//! enrollment key gets none of it, only where its admission stands ([`admission`]).
//!
//! [`Advice`]: prro_telemetry_contract::Advice

pub mod admission;
pub mod admission_page;
pub mod alerts;
pub mod auth;
pub mod channel;
pub mod config;
pub mod export;
pub mod forced_offline;
pub mod gzip;
pub mod health;
pub mod ingest;
pub mod limits;
pub mod logfile;
pub mod names;
pub mod overview;
pub mod pace;
pub mod reports;
pub mod retention;
pub mod silence;
pub mod state;
pub mod store;
pub mod util;
pub mod web;

use std::time::Duration;

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::Router;
use prro_telemetry_contract::{PULSE_PATH, REPORTS_PATH};

use crate::state::Shared;

/// Every route, under `base_path`.
pub fn router(st: Shared) -> Router {
    // Every path carries the prefix itself (not `nest`): `{base}/` and `{base}` must both
    // reach the overview, whatever the web server forwards.
    let base = st.cfg.base_path.clone();
    Router::new()
        .route(&format!("{base}{PULSE_PATH}"), post(ingest::pulse))
        .route(&format!("{base}{REPORTS_PATH}"), post(ingest::report))
        .route(&format!("{base}/health"), get(|| async { "ok" }))
        .merge(web::routes(&base))
        // Ingest reads its bodies itself, with its own caps; forms keep a small one.
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(st)
}

/// The background loops: the monitor (silence, stopped registers, quota, digest, retention)
/// and the Telegram sender. They stop when `stop` fires.
pub fn spawn_loops(st: Shared, stop: tokio::sync::watch::Receiver<bool>) {
    let monitor_every = Duration::from_secs(st.cfg.silence.monitor_interval_seconds.max(5));
    let flush_every = Duration::from_secs(st.cfg.telegram.flush_interval_seconds.max(5));
    let (s1, mut stop1) = (st.clone(), stop.clone());
    tokio::spawn(async move {
        loop {
            if let Err(e) = silence::tick(&s1).await {
                tracing::error!(error = %e, "monitor tick failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(monitor_every) => {}
                _ = stop1.changed() => break,
            }
        }
    });
    let mut stop2 = stop;
    tokio::spawn(async move {
        loop {
            if let Err(e) = alerts::flush(&st).await {
                tracing::error!(error = %e, "alert flush failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(flush_every) => {}
                _ = stop2.changed() => break,
            }
        }
    });
}
