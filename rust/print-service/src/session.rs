//! The program in a person's Windows session (`print-service session`): on a terminal server
//! every cashier's receipt printer is redirected into the cashier's own session, where only a
//! program running in that session sees it. One such run per session, started at logon.
//!
//! * It listens on `127.0.0.1:<base port + session number>` ([`port`]) — where the answering
//!   program of that session looks for it — and not on the settings' `listen`.
//! * Its log is a file of its own ([`log_path`]): the settings are one file for every session.
//! * It has no window: started at logon it leaves the console Windows gave it
//!   ([`leave_own_console`]). Started by hand in a console it stays there, and Ctrl-C stops it.
//! * It ends with the session: Windows ends it at logoff, without telling it first (a process
//!   that prints through GDI gets no logoff notice). What the Windows queue already has stays
//!   there; jobs still in this program's memory are gone with the session.
//!
//! What asks Windows is in `winsession` (Windows only); a build for another system has one
//! session, number 0.

use std::ffi::OsString;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};

use crate::config::{self, Settings};
use crate::log::{self, LogFile};
use crate::Program;

/// The Windows session this process is in; 0 on a system without them.
pub fn id() -> Result<u32, String> {
    #[cfg(windows)]
    return crate::winsession::id();
    #[cfg(not(windows))]
    return Ok(0);
}

/// Close the console window this process was given for itself alone, so that nobody closes it by
/// accident and the program with it. A console shared with another program (a person's command
/// prompt) is left as it is.
pub fn leave_own_console() {
    #[cfg(windows)]
    crate::winsession::leave_own_console();
}

/// The port of a session's run: the base port and the session's number.
pub fn port(base: u16, session: u32) -> Result<u16, String> {
    u32::from(base)
        .checked_add(session)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
        .ok_or_else(|| {
            format!(
                "base port {base} and Windows session {session} give no port: it must be 1 to \
                 65535 (take another --base-port)"
            )
        })
}

/// A log file's name with the session's number before the extension: `print-service.log` of
/// session 7 is `print-service.7.log`.
pub fn log_name(path: &Path, session: u32) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!(".{session}"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

/// A session's log: `log_file` of the settings (a relative one starts from the settings'
/// folder), else `print-service.log` in the person's own folder `own` ([`own_folder`]) — with
/// the session's number in its name either way.
pub fn log_path(config: &Path, log_file: Option<&Path>, own: &Path, session: u32) -> PathBuf {
    let path = match log_file {
        Some(path) => config.parent().unwrap_or(Path::new("")).join(path),
        None => own.join("print-service.log"),
    };
    log_name(&path, session)
}

/// Where a session's log goes when the settings do not say: `print-service\logs` in the person's
/// own application data (`local_app_data`: the value of `%LOCALAPPDATA%`). A cashier can always
/// write there; the settings' folder and the program's are an administrator's. Without that
/// variable: the system's folder for temporary files.
pub fn own_folder(local_app_data: Option<OsString>) -> PathBuf {
    local_app_data
        .filter(|folder| !folder.is_empty())
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("print-service")
        .join("logs")
}

/// Open the session's log, also when the settings are refused (the log is where that is said). A
/// `log_file` this person cannot write — another person may have had this session number before —
/// does not keep the printer from them: the log goes to their own folder, and says so.
fn open_log(
    config: &Path,
    settings: &Result<Settings, config::SettingsError>,
    own: &Path,
    session: u32,
) -> (Option<LogFile>, Option<String>) {
    let asked = match settings {
        Ok(settings) => settings.log_file.clone(),
        Err(_) => std::fs::read_to_string(config)
            .ok()
            .and_then(|text| config::log_file_of(&text)),
    };
    let path = log_path(config, asked.as_deref(), own, session);
    match LogFile::open(path.clone()) {
        Ok(log) => (Some(log), None),
        Err(e) => (
            LogFile::open(log_path(config, None, own, session)).ok(),
            Some(format!("cannot write the log file {}: {e}", path.display())),
        ),
    }
}

/// Run in the Windows session `session` ([`id`]) until `stop`: log, start, serve. An error has
/// been said in the log, too. `config` is an absolute path; `own` is where the log goes when the
/// settings do not say ([`own_folder`]).
pub fn run(
    config: &Path,
    base_port: u16,
    session: Result<u32, String>,
    own: &Path,
    stop: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let settings = Settings::load(config);
    // A session Windows did not tell is refused below; its log is session 0's.
    let number = session.as_ref().copied().unwrap_or(0);
    let (log, not_written) = open_log(config, &settings, own, number);
    let level = settings
        .as_ref()
        .map_or(tracing::Level::INFO, |s| s.log_level);
    log::init(level, log);
    tracing::info!(session = number, base_port, config = %config.display(), "print service starting in a Windows session");
    if let Some(why) = not_written {
        tracing::warn!("{why}; the log is this one instead");
    }

    let started = session
        .map_err(|e| anyhow!("cannot tell which Windows session this is: {e}"))
        .and_then(|session| port(base_port, session).map_err(|e| anyhow!(e)))
        .and_then(|port| {
            let mut settings = settings.context("the settings are refused")?;
            let listen = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            tracing::info!(%listen, not_used = %settings.listen, "listening on this session's port; the settings' listen is not used in a session");
            settings.listen = listen;
            Program::start(settings)
        });
    let ended = started.and_then(|program| Ok(program.run(stop)?));
    if let Err(reason) = &ended {
        tracing::error!(
            session = number,
            "the print service did not start or ended with an error: {reason:#}"
        );
    }
    ended
}
