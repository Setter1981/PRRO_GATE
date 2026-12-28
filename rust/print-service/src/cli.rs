//! The command line: `serve`, or only `--config <file>`, serves in the console; `service …` is the
//! Windows service; `session …` serves in a person's Windows session.
//!
//! `serve`, `service` and `session` need no settings file: without one there are the defaults and no named
//! printer, and every printer is described in the request.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::config::Flags;
use crate::service::{check_name, DEFAULT_NAME};

#[derive(Debug, Parser)]
#[command(
    name = "print-service",
    version = crate::VERSION_LINE,
    about = "Local print service: many printers, one queue each, neutral print elements over local HTTP + JSON",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
pub struct Cli {
    /// The settings file (TOML): serve in this console until Ctrl-C.
    #[arg(long, required = true)]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Serve in this console until Ctrl-C, with a settings file or without one.
    Serve {
        /// The settings file (TOML). Without it: the defaults, and only printers described in
        /// the request (version 2 of the contract).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Listen on this address instead of the settings' `listen` (default 127.0.0.1:9120). An
        /// address beyond this computer lets any program that can reach the port print.
        #[arg(long, value_name = "IP:PORT")]
        listen: Option<SocketAddr>,
        #[command(flatten)]
        flags: Flags,
    },
    /// The print service as a Windows service: it runs without anybody logged on, starts with
    /// Windows, and is stopped gracefully by the service manager.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// The print service in a person's own Windows session (a terminal server: every cashier's
    /// printer is redirected into the cashier's session). Started at logon in every session; it
    /// shows no window and ends with the session.
    Session {
        /// The settings file (TOML), one for every session. Its `listen` is not used here. Without
        /// it: the defaults, and only printers described in the request (version 2 of the
        /// contract).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Listen on 127.0.0.1:<base port + number of the Windows session>.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        base_port: u16,
        #[command(flatten)]
        flags: Flags,
    },
}

/// What a Windows service runs with: `service install` writes it into the service's own command
/// line, `service run` reads it back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct Launch {
    /// The settings file (TOML). Without it: the defaults, and only printers described in the
    /// request (version 2 of the contract).
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Listen on this address instead of the settings' `listen` (default 127.0.0.1:9120). An
    /// address beyond this computer lets any program that can reach the port print; Windows
    /// Firewall must let them in.
    #[arg(long, value_name = "IP:PORT")]
    pub listen: Option<SocketAddr>,
    #[command(flatten)]
    pub flags: Flags,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum ServiceCommand {
    /// Register the service (needs an administrator's command prompt). The settings are checked
    /// first. The service is registered, not started: start it with `sc start <name>` or from
    /// the Services list.
    Install {
        #[command(flatten)]
        launch: Launch,
        /// The service's name.
        #[arg(long, default_value = DEFAULT_NAME, value_parser = check_name)]
        name: String,
    },
    /// Stop the service gracefully and take it off the list of services (needs an
    /// administrator's command prompt). It is never killed. The settings and the log stay.
    Uninstall {
        /// The service's name.
        #[arg(long, default_value = DEFAULT_NAME, value_parser = check_name)]
        name: String,
        /// How long to wait for the graceful stop, seconds.
        #[arg(long, default_value_t = 90)]
        wait_seconds: u64,
    },
    /// What the service manager starts. Not for a console: use `print-service serve` there.
    Run {
        #[command(flatten)]
        launch: Launch,
        /// The service's name.
        #[arg(long, default_value = DEFAULT_NAME, value_parser = check_name)]
        name: String,
    },
}
