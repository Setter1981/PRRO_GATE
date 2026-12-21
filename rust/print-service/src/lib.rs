//! `print-service` — a local print service for receipt printers.
//!
//! One service serves many printers. A caller sends a job of neutral print elements over local
//! HTTP + JSON (the contract: the `print-contract` crate), naming a printer of the settings; the
//! service lays the job out for that printer's capabilities, refuses at once what it cannot
//! print, and queues the ready bytes. Every printer has its own queue and its own worker, so a
//! hung printer never delays another.
//!
//! Modules: [`config`] (the settings file), [`caps`] and [`codepage`] (what a printer can do),
//! [`render`] (the layout every method prints, and its ESC/POS bytes), [`device`] (the output
//! seam: `escpos_tcp`, `file`), [`spooler`] (`windows_raw`: the Windows print queue, everything
//! but the Windows calls), `winspool` (those calls; Windows only), [`plan`] (`windows_driver`:
//! the layout on the driver's page as drawing commands, pure), [`driver`] (`windows_driver`:
//! everything but the drawing calls), `wingdi` (those calls; Windows only), [`printers`] (queues
//! and workers), [`api`] (the routes). Operator's guide: `docs/operations/print-service.md`.
//!
//! The output methods differ by operating system and are compiled per platform; the core
//! (queues, layout, settings, routes) is one. All `unsafe` code is in `winspool` and `wingdi`.

#![deny(unsafe_code)]

pub mod api;
pub mod caps;
pub mod codepage;
pub mod config;
pub mod device;
pub mod driver;
pub mod plan;
pub mod printers;
pub mod render;
pub mod spooler;
pub mod time;
#[cfg(windows)]
#[allow(unsafe_code)]
mod wingdi;
#[cfg(windows)]
#[allow(unsafe_code)]
mod winspool;

use std::future::Future;

pub use config::{Settings, SettingsError};

/// Serve on `listener` until `shutdown` completes, then stop gracefully: accept nothing new,
/// let the requests in flight end (each is bounded by the service's maximum wait), give the
/// workers `stop_grace` from the stop signal to finish the job in hand, return. Jobs still
/// queued are dropped (the queue is in memory).
pub async fn serve<F>(
    settings: Settings,
    listener: tokio::net::TcpListener,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let reg = printers::Registry::start(&settings);
    let app = api::router(reg.clone());
    let on_stop = reg.clone();
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            on_stop.begin_stop();
        })
        .await;
    reg.begin_stop();
    reg.join_workers().await;
    tracing::info!("stopped");
    served
}
