//! `print-service --config <settings.toml>` — serve until Ctrl-C / SIGTERM, then stop
//! gracefully.

use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use print_service::Settings;

#[derive(Parser)]
#[command(
    name = "print-service",
    version,
    about = "Local print service: many printers, one queue each, neutral print elements over local HTTP + JSON"
)]
struct Cli {
    /// The settings file (TOML).
    #[arg(long)]
    config: PathBuf,
}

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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let settings = Settings::load(&cli.config).context("the settings are refused")?;
    tracing_subscriber::fmt()
        .with_max_level(settings.log_level)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let listener = tokio::net::TcpListener::bind(settings.listen)
        .await
        .with_context(|| format!("cannot listen on {}", settings.listen))?;
    tracing::info!(
        listen = %settings.listen,
        printers = settings.printers.len(),
        inline = settings.allow_inline_printer,
        version = env!("CARGO_PKG_VERSION"),
        "print-service serving"
    );
    print_service::serve(settings, listener, shutdown_signal()).await?;
    Ok(())
}
