//! The licensing server: who paid for which register until when, and the short, rolling licences
//! the gateways fetch by themselves.
//!
//! It is its own program with its own SQLite file: the list of who paid shares neither a file
//! nor a process with the telemetry. It never "revokes": it only stops issuing, and a licence
//! lasts at most 40 days.
//!
//! Signing: the gateways believe a licence signed by this server's ISSUING key only under a
//! delegation signed by the owner's offline ROOT key (`prro-license-contract`). A taken server
//! can issue nothing beyond the delegation's end.

pub mod actions;
pub mod attention;
pub mod check;
pub mod cli;
pub mod config;
pub mod export;
pub mod keys;
pub mod limits;
pub mod pages;
pub mod state;
pub mod store;
pub mod term;
pub mod util;
pub mod web;

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::Router;
use prro_license_contract::{CHECK_PATH, MAX_BODY_BYTES};

use crate::state::Shared;

/// Every route, under `base_path`.
pub fn router(st: Shared) -> Router {
    // Every path carries the prefix itself (not `nest`): `{base}/` and `{base}` both reach «Каси».
    let base = st.cfg.base_path.clone();
    Router::new()
        .route(&format!("{base}{CHECK_PATH}"), post(check::handle))
        .route(&format!("{base}/health"), get(|| async { "ok" }))
        .merge(web::routes(&base))
        .merge(pages::routes(&base))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(st)
}
