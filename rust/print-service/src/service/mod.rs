//! The print service as a Windows service: it runs without anybody logged on, starts with
//! Windows, and is stopped by the service manager the way Ctrl-C stops it in a console.
//!
//! What is here is platform-neutral (the name, the launch arguments, the start, the log, the
//! exit code); what talks to the Windows service manager is in `windows`, compiled on Windows
//! only.

#[cfg(windows)]
#[allow(unsafe_code)] // `define_windows_service!` expands to an unsafe block; nothing else is.
pub mod windows;

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;

use crate::config::{self, Platform, Settings};
use crate::log::{self, LogFile};
use crate::{Program, BLOCKED_CALLS_AT_EXIT};

/// The service's name when none is given.
pub const DEFAULT_NAME: &str = "PrroPrintService";

/// The exit code the service manager records for a service that could not start, or that ended
/// with an error. The log says why.
pub const EXIT_FAILED: u32 = 1;

/// A service name the service manager and a command line both take as it is: the same letters as
/// a printer's name.
pub fn check_name(name: &str) -> Result<String, String> {
    if config::valid_name(name) {
        Ok(name.to_string())
    } else {
        Err("use 1 to 64 latin letters, digits, '-', '_' or '.'".to_string())
    }
}

/// The arguments the service manager starts the program with.
pub fn launch_arguments(config: &Path, name: &str) -> Vec<OsString> {
    vec![
        "service".into(),
        "run".into(),
        "--config".into(),
        config.into(),
        "--name".into(),
        name.into(),
    ]
}

/// A service's log: `log_file` of the settings (a relative one starts from the settings' folder),
/// else `logs\print-service.log` beside the settings.
fn log_path(config: &Path, log_file: Option<&Path>) -> PathBuf {
    let home = config.parent().unwrap_or(Path::new(""));
    match log_file {
        Some(path) => home.join(path),
        None => home.join("logs").join("print-service.log"),
    }
}

/// What `service install` registers.
#[derive(Debug, PartialEq, Eq)]
pub struct Installation {
    /// The settings file, as an absolute path: the service manager starts the program elsewhere.
    pub config: PathBuf,
    /// Where the service will write its log.
    pub log: PathBuf,
}

/// Check the settings the service is to run with: a service that would only refuse to start is
/// not registered.
pub fn installation(config: &Path) -> anyhow::Result<Installation> {
    installation_on(config, Platform::THIS)
}

/// [`installation`] as a build for `platform` checks it.
pub fn installation_on(config: &Path, platform: Platform) -> anyhow::Result<Installation> {
    let config = std::path::absolute(config).context("the settings file's path")?;
    let settings = Settings::load_on(&config, platform)
        .and_then(Settings::for_a_service)
        .context("the settings are refused")?;
    let log = log_path(&config, settings.log_file.as_deref());
    Ok(Installation { config, log })
}

/// What the service manager is told a stop may take: the requests in flight, the jobs in hand,
/// the calls into Windows that do not return, and a margin.
pub fn stop_wait(settings: &Settings) -> Duration {
    settings.max_wait + settings.stop_grace + BLOCKED_CALLS_AT_EXIT + Duration::from_secs(5)
}

/// Open the service's log, also when the settings are refused (the log is where that is said):
/// then `log_file` is taken from the text as it is. A log that cannot be opened refuses the
/// start, which is then said in the usual place.
fn open_log(
    config: &Path,
    settings: &Result<Settings, config::SettingsError>,
) -> (Option<LogFile>, anyhow::Result<()>) {
    let asked = match settings {
        Ok(settings) => settings.log_file.clone(),
        Err(_) => std::fs::read_to_string(config)
            .ok()
            .and_then(|text| config::log_file_of(&text)),
    };
    let path = log_path(config, asked.as_deref());
    match LogFile::open(path.clone()) {
        Ok(log) => (Some(log), Ok(())),
        Err(e) => (
            LogFile::open(log_path(config, None)).ok(),
            Err(e).with_context(|| format!("cannot write the log file {}", path.display())),
        ),
    }
}

/// The service's life between "starting" and "stopped": start, log, serve until `stop`. Returns
/// the exit code to report (0: stopped as asked).
///
/// `running` is called once the service listens, with [`stop_wait`]; when the start fails it is
/// not called at all and the reason is in the log.
pub fn serve(
    name: &str,
    config: &Path,
    running: impl FnOnce(Duration),
    stop: impl Future<Output = ()> + Send + 'static,
) -> u32 {
    serve_on(Platform::THIS, name, config, running, stop)
}

/// [`serve`] with the settings checked as a build for `platform` checks them.
pub fn serve_on(
    platform: Platform,
    name: &str,
    config: &Path,
    running: impl FnOnce(Duration),
    stop: impl Future<Output = ()> + Send + 'static,
) -> u32 {
    let settings = Settings::load_on(config, platform).and_then(Settings::for_a_service);
    let (log, log_opened) = open_log(config, &settings);
    let level = settings
        .as_ref()
        .map_or(tracing::Level::INFO, |s| s.log_level);
    log::init(level, log);
    tracing::info!(service = name, config = %config.display(), "service starting");

    let started = settings
        .context("the settings are refused")
        .and_then(|settings| {
            log_opened?;
            let wait = stop_wait(&settings);
            Ok((Program::start(settings)?, wait))
        });
    let (program, wait) = match started {
        Ok(started) => started,
        Err(reason) => {
            tracing::error!(service = name, "the service did not start: {reason:#}");
            return EXIT_FAILED;
        }
    };
    running(wait);
    match program.run(stop) {
        Ok(()) => 0,
        Err(error) => {
            tracing::error!(service = name, %error, "the service ended with an error");
            EXIT_FAILED
        }
    }
}
