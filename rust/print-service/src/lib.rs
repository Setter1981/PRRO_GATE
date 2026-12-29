//! `print-service` — a local print service for receipt printers.
//!
//! One service serves many printers. A caller sends a job of neutral print elements over
//! HTTP + JSON (the contract: the `print-contract` crate), naming a printer of the settings
//! (version 1) or describing the printer itself (version 2: the service then needs no settings
//! file); the service lays the job out for that printer's capabilities, refuses at once what it
//! cannot print, and queues the ready bytes. Every printer has its own queue and its own worker,
//! so a hung printer never delays another.
//!
//! Modules: [`config`] (the settings), [`caps`] and [`codepage`] (what a printer can do),
//! [`described`] (a printer described in a version 2 request),
//! [`fit`] and [`substitute`] (what is changed in a job so that this printer can print it),
//! [`render`] (the layout every method prints, and its ESC/POS bytes), [`picture`] and `code128`
//! (the codes the service draws itself), [`label`] (a label for a label printer, measured), `tspl` and
//! `zpl` (its commands in the two languages), [`drawn`] (a text the service draws itself), [`test_label`] (what is on the one that shows how a printer
//! is set up), [`label_printers`] (those the settings name), `preview` (the layout as an answer),
//! [`device`] (the output seam: `escpos_tcp`, `file`), [`spooler`] (`windows_raw`: the Windows print queue, everything
//! but the Windows calls), [`windows_queue`] (what such a queue says of its printer and of a job, as
//! version 2 answers it), `winspool` (the calls; Windows only), [`plan`] (`windows_driver`:
//! the layout on the driver's page as drawing commands, pure), [`driver`] (`windows_driver`:
//! everything but the drawing calls), `wingdi` (those calls; Windows only), [`serial`] (a serial
//! port: everything but the system's calls), `winserial` and `unixserial` (those calls, one of them
//! in a build), [`usb`] (which of the connected USB printers is meant), `usbprint` and `usblp` (their
//! calls, on Windows and on Linux), [`status`] (what a printer says of itself), [`printers`] (queues and workers), [`api`] and `api_v2` (the routes of the two
//! versions), `caller` and [`origins`] (which web pages may call), [`cli`] (the command line),
//! [`log`] (the console or a file), [`service`] (the program as a Windows service), [`session`] (the
//! program in a person's
//! Windows session, on a terminal server; its Windows calls: `winsession`). Operator's guide:
//! `docs/operations/print-service.md`.
//!
//! The output methods differ by operating system and are compiled per platform; the core
//! (queues, layout, settings, routes) is one. All `unsafe` code is in `winspool`, `wingdi`,
//! `winserial`, `unixserial`, `usbprint`, `usblp` and `winsession`, and in the entry point a macro
//! makes in `service::windows`.

#![deny(unsafe_code)]

pub mod api;
mod api_v2;
mod caller;
pub mod caps;
pub mod cli;
mod code128;
pub mod codepage;
pub mod config;
pub mod described;
pub mod device;
pub mod drawn;
pub mod driver;
pub mod fit;
mod image;
pub mod label;
pub mod label_font;
pub mod label_printers;
pub mod log;
pub mod origins;
pub mod picture;
pub mod plan;
mod preview;
pub mod printers;
pub mod render;
pub mod serial;
pub mod service;
pub mod session;
pub mod spooler;
pub mod status;
pub mod substitute;
pub mod table;
pub mod test_label;
pub mod time;
mod tspl;
#[cfg(unix)]
#[allow(unsafe_code)]
mod unixserial;
pub mod usb;
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod usblp;
#[cfg(windows)]
#[allow(unsafe_code)]
mod usbprint;
pub mod windows_queue;
#[cfg(windows)]
#[allow(unsafe_code)]
mod wingdi;
#[cfg(windows)]
#[allow(unsafe_code)]
mod winserial;
#[cfg(windows)]
#[allow(unsafe_code)]
mod winsession;
#[cfg(windows)]
#[allow(unsafe_code)]
mod winspool;
mod zpl;

use std::future::Future;
use std::time::Duration;

use anyhow::Context;

pub use config::{Settings, SettingsError};

/// Which build this is: the version and the commit, `0.1.0+16706dfe` (`build.rs`).
pub const BUILD: &str = env!("PRINT_SERVICE_BUILD_ID");

/// The platform it is built for, `x86_64-pc-windows-msvc` (`build.rs`).
pub const TARGET: &str = env!("PRINT_SERVICE_BUILD_TARGET");

/// What `--version` says after the program's name, the gateway's way:
/// `0.1.0+16706dfe (x86_64-pc-windows-msvc)`.
pub const VERSION_LINE: &str = concat!(
    env!("PRINT_SERVICE_BUILD_ID"),
    " (",
    env!("PRINT_SERVICE_BUILD_TARGET"),
    ")"
);

/// After the stop: how long a device call still blocked in a thread (a hung print spooler) may
/// delay the exit. Such a call cannot be cancelled, and the runtime would otherwise wait for it
/// for ever.
const BLOCKED_CALLS_AT_EXIT: Duration = Duration::from_secs(1);

/// The program, started: it listens, and nothing is left that could refuse the start.
pub struct Program {
    settings: Settings,
    runtime: tokio::runtime::Runtime,
    listener: tokio::net::TcpListener,
}

impl Program {
    pub fn start(mut settings: Settings) -> anyhow::Result<Program> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("cannot start the async runtime")?;
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind(settings.listen))
            .with_context(|| format!("cannot listen on {}", settings.listen))?;
        // The address it really has (the log's): the settings may ask for any free port.
        settings.listen = listener.local_addr()?;
        Ok(Program {
            settings,
            runtime,
            listener,
        })
    }

    /// [`serve`] until `shutdown` completes; returns when the program may exit.
    pub fn run<F>(self, shutdown: F) -> std::io::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        tracing::info!(
            listen = %self.settings.listen,
            printers = self.settings.printers.len(),
            label_printers = self.settings.label_printers.len(),
            inline = self.settings.allow_inline_printer,
            version = env!("CARGO_PKG_VERSION"),
            build = BUILD,
            target = TARGET,
            "print-service serving"
        );
        for key in &self.settings.ignored {
            tracing::warn!("settings: this version does not know the key {key:?} and ignores it");
        }
        if let Some(line) = config::open_to_others(self.settings.listen) {
            tracing::warn!("{line}");
        }
        if self.settings.allowed_origins.any() {
            tracing::warn!(
                "allowed_origins is \"*\": any web page that a person here opens can print and open \
                 the cash drawer"
            );
        }
        if let Some(line) = self.settings.no_named_printer() {
            tracing::info!("{line}");
        }
        let served = self
            .runtime
            .block_on(serve(self.settings, self.listener, shutdown));
        self.runtime.shutdown_timeout(BLOCKED_CALLS_AT_EXIT);
        served
    }
}

/// Serve on `listener` until `shutdown` completes, then stop gracefully: accept nothing new,
/// let the requests in flight end (each is bounded by the service's maximum wait), give the
/// workers `stop_grace` from the stop signal to finish the job in hand, return. Jobs still
/// queued are dropped (the queue is in memory).
pub async fn serve<F>(
    mut settings: Settings,
    listener: tokio::net::TcpListener,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    // For `GET /v2/about`: a caller may bring a listener of its own.
    settings.listen = listener.local_addr()?;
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
