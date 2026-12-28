//! `print-service serve [--config <settings.toml>] [--listen <ip:port>]`, or only
//! `print-service --config <settings.toml>` — serve until Ctrl-C / SIGTERM, then stop
//! gracefully. `print-service service install | uninstall | run` — the same as a Windows service.
//! `print-service session [--config <settings.toml>] --base-port <port>` — the same in a person's
//! Windows session (a terminal server).

use std::net::SocketAddr;
use std::path::Path;

use anyhow::Context;
use clap::Parser;
use print_service::cli::{Cli, Command, ServiceCommand};
use print_service::config::Flags;
use print_service::log::{self, LogFile};
use print_service::{session, Program, Settings};

/// SIGTERM; never on a system without it.
async fn terminated() {
    #[cfg(unix)]
    if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        s.recv().await;
        return;
    }
    std::future::pending::<()>().await
}

async fn shutdown_signal() {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminated() => {}
    }
}

/// The stop of a run in a session, which may have no console to press Ctrl-C in: then only the
/// session's end stops it.
async fn session_stopped() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminated() => {}
    }
}

fn in_session(config: Option<&Path>, base_port: u16, flags: &Flags) -> anyhow::Result<()> {
    session::leave_own_console();
    // Without a console a panic's message has nowhere to go but the log.
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        tracing::error!("{panic}");
        usual(panic);
    }));
    let config = config
        .map(std::path::absolute)
        .transpose()
        .context("the settings file's path")?;
    // The settings' relative paths start from the settings' folder: at logon Windows starts the
    // program in a folder of its own choice. A folder that cannot be entered: the settings in it
    // cannot be read either, and that is said in the log.
    if let Some(home) = config.as_deref().and_then(Path::parent) {
        let _ = std::env::set_current_dir(home);
    }
    let own = session::own_folder(std::env::var_os("LOCALAPPDATA"));
    let stop = session_stopped();
    let config = config.as_deref();
    session::run(config, base_port, flags, session::id(), &own, stop)
}

fn console(config: Option<&Path>, listen: Option<SocketAddr>, flags: &Flags) -> anyhow::Result<()> {
    let mut settings = match config {
        Some(config) => Settings::load(config).context("the settings are refused")?,
        None => Settings::default(),
    }
    .with_flags(flags)?;
    if let Some(listen) = listen {
        settings.listen = listen;
    }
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
        ServiceCommand::Install { launch, name } => {
            let installation = installation(&launch)?;
            windows::install(&name, &std::env::current_exe()?, &installation)?;
            println!(
                "SERVICE_INSTALLED OK name={name} config={} listen={} log={}\n\
                 It starts with Windows. Start it now: sc start {name}",
                installation.config(),
                installation.listen,
                installation.log.display()
            );
            if let Some(line) = print_service::config::open_to_others(installation.listen) {
                println!(
                    "WARNING: {line}. Windows Firewall lets other computers in only by a rule."
                );
            }
            Ok(())
        }
        ServiceCommand::Uninstall { name, wait_seconds } => {
            windows::uninstall(&name, std::time::Duration::from_secs(wait_seconds))?;
            println!(
                "SERVICE_UNINSTALLED OK name={name}\nThe settings and the log were not touched."
            );
            Ok(())
        }
        ServiceCommand::Run { launch, name } => windows::run(name, launch),
    }
}

#[cfg(not(windows))]
fn service(_command: ServiceCommand) -> anyhow::Result<()> {
    anyhow::bail!("Windows services exist only on Windows; use `print-service serve` here")
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match (cli.command, cli.config) {
        (Some(Command::Service { command }), _) => service(command),
        (
            Some(Command::Session {
                config,
                base_port,
                flags,
            }),
            _,
        ) => in_session(config.as_deref(), base_port, &flags),
        (
            Some(Command::Serve {
                config,
                listen,
                flags,
            }),
            _,
        ) => console(config.as_deref(), listen, &flags),
        (None, Some(config)) => console(Some(&config), None, &Flags::default()),
        // The parser has already asked for one of the two.
        (None, None) => anyhow::bail!("--config <file> is required"),
    }
}
