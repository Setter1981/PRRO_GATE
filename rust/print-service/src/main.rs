//! `print-service --config <settings.toml>` — serve until Ctrl-C / SIGTERM, then stop
//! gracefully. `print-service service install | uninstall | run` — the same as a Windows service.

use std::path::Path;

use anyhow::Context;
use clap::Parser;
use print_service::cli::{Cli, Command, ServiceCommand};
use print_service::log::{self, LogFile};
use print_service::{Program, Settings};

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

fn console(config: &Path) -> anyhow::Result<()> {
    let settings = Settings::load(config).context("the settings are refused")?;
    let file = match &settings.log_file {
        Some(path) => Some(
            LogFile::open(path.clone())
                .with_context(|| format!("cannot write the log file {}", path.display()))?,
        ),
        None => None,
    };
    log::init(settings.log_level, file);
    Program::start(settings)?.run(shutdown_signal())?;
    Ok(())
}

#[cfg(windows)]
fn service(command: ServiceCommand) -> anyhow::Result<()> {
    use print_service::service::{installation, windows};
    match command {
        ServiceCommand::Install { config, name } => {
            let installation = installation(&config)?;
            windows::install(&name, &std::env::current_exe()?, &installation)?;
            println!(
                "SERVICE_INSTALLED OK name={name} config={} log={}\n\
                 It starts with Windows. Start it now: sc start {name}",
                installation.config.display(),
                installation.log.display()
            );
            Ok(())
        }
        ServiceCommand::Uninstall { name, wait_seconds } => {
            windows::uninstall(&name, std::time::Duration::from_secs(wait_seconds))?;
            println!(
                "SERVICE_UNINSTALLED OK name={name}\nThe settings and the log were not touched."
            );
            Ok(())
        }
        ServiceCommand::Run { config, name } => windows::run(name, config),
    }
}

#[cfg(not(windows))]
fn service(_command: ServiceCommand) -> anyhow::Result<()> {
    anyhow::bail!("Windows services exist only on Windows; use `print-service --config` here")
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match (cli.command, cli.config) {
        (Some(Command::Service { command }), _) => service(command),
        (None, Some(config)) => console(&config),
        // The parser has already asked for one of the two.
        (None, None) => anyhow::bail!("--config <file> is required"),
    }
}
