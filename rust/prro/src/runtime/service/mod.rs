//! The gateway as a Windows service.
//!
//! A register PC must run the gateway without anybody logged on and without a console
//! window that somebody can close; and stopping it — by an administrator or by the machine
//! going down — must be the same graceful stop as Ctrl+C in a console (frozen invariant #9),
//! not a killed process.
//!
//! * `prro service install --config <prro.toml>` registers the service (automatic start,
//!   started again after a crash);
//! * the service manager then starts `prro service run --config … --name …`, which serves
//!   exactly as `prro serve` does, from the config's own folder, writing its log to
//!   `logs\prro-service-YYYY-MM-DD.log` beside the config (a service has no console);
//! * `prro service uninstall` stops it gracefully and takes it off the list of services —
//!   the databases, the config and the logs are not touched.
//!
//! What is here is platform-neutral (names, paths, the stop signal, the log file); what
//! talks to the Windows service manager is in `windows`, compiled on Windows only.

pub mod log;
#[cfg(windows)]
pub mod windows;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// The service's name when none is given.
pub const DEFAULT_SERVICE_NAME: &str = "PrroGateway";
/// Log files are `<LOG_PREFIX>-YYYY-MM-DD.log`.
pub const LOG_PREFIX: &str = "prro-service";
/// How many days of log files are kept.
pub const LOG_KEEP_DAYS: usize = 30;
/// The longest name accepted.
pub const NAME_MAX_CHARS: usize = 80;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ServiceError {
    #[error(
        "service name {0:?} is not usable: 1-80 characters of latin letters, digits, '-', '_' \
         or '.'"
    )]
    BadName(String),
    #[error("config file {0} does not exist")]
    ConfigMissing(PathBuf),
    #[error("config file {0} has no folder")]
    ConfigWithoutFolder(PathBuf),
    #[error("this needs an administrator's command prompt (access denied)")]
    NeedsAdministrator,
    #[error("service {0:?} is already installed")]
    AlreadyInstalled(String),
    #[error("service {0:?} is not installed")]
    NotInstalled(String),
    #[error("service {name:?} did not stop within {seconds} s - it was NOT uninstalled")]
    DidNotStop { name: String, seconds: u64 },
    #[error(
        "`prro service run` is started by the Windows service manager, not by hand - use \
         `prro serve` in a console, or `prro service install` and start the service"
    )]
    NotStartedByServiceManager,
    #[error("Windows services exist only on Windows")]
    NotWindows,
    #[error("Windows service manager: {0}")]
    Other(String),
}

/// A service name the service manager and a command line both take as it is.
pub fn check_name(name: &str) -> Result<(), ServiceError> {
    let usable = !name.is_empty()
        && name.chars().count() <= NAME_MAX_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if usable {
        Ok(())
    } else {
        Err(ServiceError::BadName(name.to_string()))
    }
}

/// Where a service installed for one config lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The config, as an absolute path.
    pub config: PathBuf,
    /// The config's folder: the service's working directory, so the config's relative paths
    /// mean what they mean when `prro serve` is run from that folder.
    pub home: PathBuf,
    /// Where the service writes its log.
    pub log_dir: PathBuf,
}

/// The layout for `config`, which must exist.
pub fn layout(config: &Path) -> Result<Layout, ServiceError> {
    if !config.is_file() {
        return Err(ServiceError::ConfigMissing(config.to_path_buf()));
    }
    let config = std::path::absolute(config).map_err(|e| ServiceError::Other(format!("{e}")))?;
    let Some(home) = config.parent().map(Path::to_path_buf) else {
        return Err(ServiceError::ConfigWithoutFolder(config));
    };
    let log_dir = home.join("logs");
    Ok(Layout {
        config,
        home,
        log_dir,
    })
}

/// The arguments the service manager starts the program with.
pub fn launch_arguments(config: &Path, name: &str) -> Vec<OsString> {
    vec![
        OsString::from("service"),
        OsString::from("run"),
        OsString::from("--config"),
        config.as_os_str().to_os_string(),
        OsString::from("--name"),
        OsString::from(name),
    ]
}

/// The service manager's "stop" (or the machine going down), as seen by the serving code.
///
/// Level-triggered: a stop that arrived before anybody waited is still seen.
#[derive(Debug, Clone)]
pub struct StopSignal(tokio::sync::watch::Receiver<bool>);

/// The sending side of [`StopSignal`].
#[derive(Debug)]
pub struct StopHandle(tokio::sync::watch::Sender<bool>);

/// A fresh stop signal and its handle.
pub fn stop_channel() -> (StopHandle, StopSignal) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    (StopHandle(tx), StopSignal(rx))
}

impl StopHandle {
    /// Ask the serving code to stop. Safe to call more than once.
    pub fn stop(&self) {
        self.0.send_replace(true);
    }
}

impl StopSignal {
    /// Resolves when a stop was asked for — or when nobody is left who could ask (the
    /// handle is gone): the gateway then stops gracefully rather than serving on without a
    /// way to be stopped.
    pub async fn wait(mut self) {
        while !*self.0.borrow_and_update() {
            if self.0.changed().await.is_err() {
                return;
            }
        }
    }

    /// A stop was already asked for.
    pub fn is_stopped(&self) -> bool {
        *self.0.borrow()
    }
}
