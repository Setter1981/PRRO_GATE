//! The commands. Each one that changes something calls the same function as the page.

use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use chrono::NaiveDate;
use clap::{Args, Parser, Subcommand};
use prro_release_trust::{public_key_of, to_hex};

use crate::actions::{self, Basis, Change, DealerChange};
use crate::config::Config;
use crate::state::{self, Clock, Shared};
use crate::{export, keys, router, web};

/// The `who` of everything done by a command.
pub const WHO: &str = "cli";

#[derive(Parser)]
#[command(
    name = "prro-licenses",
    version,
    about = "The licensing server of the PRRO gateways, and its commands"
)]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Args)]
pub struct ConfigArg {
    #[arg(long)]
    config: PathBuf,
}

#[derive(Args)]
pub struct RegisterArg {
    #[command(flatten)]
    config: ConfigArg,
    /// The register's fiscal number.
    #[arg(long)]
    register: String,
    /// Kept in the log: an invoice number, a reason.
    #[arg(long, default_value = "")]
    note: String,
}

#[derive(Args)]
pub struct DealerAnswerArg {
    #[command(flatten)]
    config: ConfigArg,
    #[arg(long)]
    register: String,
    /// The EDRPOU of the dealer the client named: nothing is done if it names another by now.
    #[arg(long)]
    dealer: String,
}

#[derive(Args)]
pub struct DealerArg {
    #[command(flatten)]
    config: ConfigArg,
    #[arg(long)]
    edrpou: String,
}

fn basis(s: &str) -> Result<Basis, String> {
    Basis::of(s).map_err(|e| e.to_string())
}

fn day(s: &str) -> Result<NaiveDate, String> {
    actions::parse_day(s).map_err(|e| e.to_string())
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Answer the gateways and serve the pages until SIGINT / SIGTERM.
    Serve(ConfigArg),
    /// Extend a register's term by months: from its last paid day, or from today when that has
    /// passed.
    Extend {
        #[command(flatten)]
        of: RegisterArg,
        #[arg(long, default_value_t = 1)]
        months: u32,
        /// paid, benefit, other_product, manual.
        #[arg(long, default_value = "paid", value_parser = basis)]
        basis: Basis,
    },
    /// Set a register's last paid day (it may cut the term short). With `--basis other_product`:
    /// a term paid to another product that we honour; the note says whose and on what evidence.
    SetUntil {
        #[command(flatten)]
        of: RegisterArg,
        /// YYYY-MM-DD.
        #[arg(long, value_parser = day)]
        until: NaiveDate,
        #[arg(long, value_parser = basis)]
        basis: Basis,
    },
    /// Give free months, or free until a date (YYYY-MM-DD).
    Benefit {
        #[command(flatten)]
        of: RegisterArg,
        #[arg(long, conflicts_with = "until", required_unless_present = "until")]
        months: Option<u32>,
        #[arg(long, value_parser = day)]
        until: Option<NaiveDate>,
    },
    /// Give a register its trial again: it begins with the register's next check.
    TrialAgain {
        #[command(flatten)]
        of: RegisterArg,
    },
    /// The dealers, and the answers to the clients who named one.
    Dealer {
        #[command(subcommand)]
        cmd: DealerCmd,
    },
    /// Correct whose a register is. Its term and trial stay; the next check gets a licence with
    /// this tax number.
    SetTaxNumber {
        #[command(flatten)]
        config: ConfigArg,
        /// The register's fiscal number.
        register: String,
        /// The owner's tax number.
        tax_number: String,
        /// Required, and kept in the log: who asked, and on what evidence.
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Name a client by the tax number (an empty name clears it).
    NameClient {
        #[command(flatten)]
        config: ConfigArg,
        #[arg(long)]
        tax_number: String,
        #[arg(long)]
        name: String,
    },
    /// The server's ISSUING key.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// The delegations: the root key lets the issuing key issue for a term.
    Delegation {
        #[command(subcommand)]
        cmd: DelegationCmd,
    },
    /// Export everything as JSON (to a new file --out, or standard output).
    Export {
        #[command(flatten)]
        config: ConfigArg,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Export the registers with their terms as CSV (to a new file --out, or standard output).
    ExportRegisters {
        #[command(flatten)]
        config: ConfigArg,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Read a password from standard input and print the `ui.password_hash` line for it.
    HashPassword {
        #[arg(long, default_value_t = 310_000)]
        iterations: u32,
    },
}

#[derive(Subcommand)]
pub enum DealerCmd {
    /// Confirm the dealer the client named, or approve the change to it.
    Confirm(DealerAnswerArg),
    /// Refuse the dealer the client named, or the change to it.
    Refuse(DealerAnswerArg),
    Add {
        #[command(flatten)]
        of: DealerArg,
        #[arg(long)]
        name: String,
    },
    Rename {
        #[command(flatten)]
        of: DealerArg,
        #[arg(long)]
        name: String,
    },
    /// Confirmed for no new register from now on; the ones it has stay.
    Suspend(DealerArg),
    Resume(DealerArg),
}

#[derive(Subcommand)]
pub enum KeyCmd {
    /// ON THE SERVER: make the issuing key's file where the config says (never over an existing
    /// one) and print its public half. Restart the server after it.
    New(ConfigArg),
}

#[derive(Subcommand)]
pub enum DelegationCmd {
    /// ON THE OWNER'S OWN MACHINE, never on the server: sign a delegation with the root key.
    Make {
        /// The root PRIVATE key's file (PKCS#8).
        #[arg(long)]
        root_key: PathBuf,
        /// The issuing PUBLIC key, 64 hex digits, as `key new` printed it on the server.
        #[arg(long)]
        issuing_key: String,
        /// For how many days from now.
        #[arg(long)]
        days: u32,
        /// The new file to write (not secret; copy it to the server).
        #[arg(long)]
        out: PathBuf,
    },
    /// ON THE SERVER: install a file `delegation make` wrote.
    Install {
        #[command(flatten)]
        config: ConfigArg,
        #[arg(long)]
        file: PathBuf,
    },
}

/// What a test replaces.
pub struct Env {
    pub clock: Arc<dyn Clock>,
    pub roots: Vec<[u8; 32]>,
}

async fn open(config: &ConfigArg, env: &Env) -> anyhow::Result<Shared> {
    let cfg = Config::load(&config.config)?;
    state::open(cfg, env.clock.clone(), env.roots.clone()).await
}

fn give(out: &mut dyn Write, path: Option<&Path>, text: &str) -> anyhow::Result<()> {
    match path {
        // Who paid is nobody else's to read.
        Some(p) => keys::write_new_file(p, text.as_bytes(), true)
            .map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?,
        None => out.write_all(text.as_bytes())?,
    }
    Ok(())
}

pub async fn run(cli: Cli, env: &Env, out: &mut dyn Write) -> anyhow::Result<()> {
    match cli.cmd {
        Cmd::Serve(config) => serve(&config, env).await?,
        Cmd::Extend { of, months, basis } => {
            term(&of, env, Change::Months(months), basis, out).await?;
        }
        Cmd::SetUntil { of, until, basis } => {
            term(&of, env, Change::Until(until), basis, out).await?;
        }
        Cmd::Benefit { of, months, until } => {
            let change = match (months, until) {
                (Some(m), None) => Change::Months(m),
                (None, Some(d)) => Change::Until(d),
                _ => anyhow::bail!("either --months or --until"),
            };
            term(&of, env, change, Basis::Benefit, out).await?;
        }
        Cmd::TrialAgain { of } => {
            let st = open(&of.config, env).await?;
            actions::trial_again(&st, WHO, &of.register, &of.note).await?;
            writeln!(out, "ok: the trial begins with the register's next check")?;
        }
        Cmd::Dealer { cmd } => dealer(cmd, env, out).await?,
        Cmd::SetTaxNumber {
            config,
            register,
            tax_number,
            note,
        } => {
            let st = open(&config, env).await?;
            actions::set_tax_number(&st, WHO, &register, &tax_number, &note).await?;
            writeln!(out, "ok")?;
        }
        Cmd::NameClient {
            config,
            tax_number,
            name,
        } => {
            let st = open(&config, env).await?;
            actions::name_client(&st, WHO, &tax_number, &name).await?;
            writeln!(out, "ok")?;
        }
        Cmd::Key {
            cmd: KeyCmd::New(config),
        } => {
            let st = open(&config, env).await?;
            let public = keys::make_key_file(&st.cfg.issuing_key)?;
            let mut tx = st.write().await?;
            actions::audit(&mut tx, st.now(), WHO, "key_new", &public, "").await?;
            tx.commit().await?;
            writeln!(
                out,
                "{public}\n(the issuing PUBLIC key, for `delegation make --issuing-key`; restart \
                 the server)"
            )?;
        }
        Cmd::Delegation { cmd } => delegation(cmd, env, out).await?,
        Cmd::Export { config, out: path } => {
            let st = open(&config, env).await?;
            let value = export::everything(&st, WHO).await?;
            give(out, path.as_deref(), &serde_json::to_string_pretty(&value)?)?;
        }
        Cmd::ExportRegisters { config, out: path } => {
            let st = open(&config, env).await?;
            let text = export::registers_csv(&st, WHO).await?;
            give(out, path.as_deref(), &text)?;
        }
        Cmd::HashPassword { iterations } => {
            eprintln!("password (one line on standard input):");
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            let password = line.trim_end_matches(['\r', '\n']);
            anyhow::ensure!(password.chars().count() >= 10, "use at least 10 characters");
            let hash = web::hash_password(password, iterations.max(10_000));
            writeln!(out, "password_hash = \"{hash}\"")?;
        }
    }
    Ok(())
}

async fn term(
    of: &RegisterArg,
    env: &Env,
    change: Change,
    basis: Basis,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let st = open(&of.config, env).await?;
    let until = actions::change_term(&st, WHO, &of.register, change, basis, &of.note).await?;
    writeln!(out, "ok: {} until {until}", of.register)?;
    Ok(())
}

async fn dealer(cmd: DealerCmd, env: &Env, out: &mut dyn Write) -> anyhow::Result<()> {
    match cmd {
        DealerCmd::Confirm(a) => {
            let st = open(&a.config, env).await?;
            actions::answer_dealer(&st, WHO, &a.register, &a.dealer, true).await?;
        }
        DealerCmd::Refuse(a) => {
            let st = open(&a.config, env).await?;
            actions::answer_dealer(&st, WHO, &a.register, &a.dealer, false).await?;
        }
        DealerCmd::Add { of, name } => {
            let st = open(&of.config, env).await?;
            actions::add_dealer(&st, WHO, &of.edrpou, &name).await?;
        }
        DealerCmd::Rename { of, name } => {
            let st = open(&of.config, env).await?;
            actions::change_dealer(&st, WHO, &of.edrpou, &DealerChange::Rename(name)).await?;
        }
        DealerCmd::Suspend(of) => {
            let st = open(&of.config, env).await?;
            actions::change_dealer(&st, WHO, &of.edrpou, &DealerChange::Suspend).await?;
        }
        DealerCmd::Resume(of) => {
            let st = open(&of.config, env).await?;
            actions::change_dealer(&st, WHO, &of.edrpou, &DealerChange::Resume).await?;
        }
    }
    writeln!(out, "ok")?;
    Ok(())
}

async fn delegation(cmd: DelegationCmd, env: &Env, out: &mut dyn Write) -> anyhow::Result<()> {
    match cmd {
        DelegationCmd::Make {
            root_key,
            issuing_key,
            days,
            out: path,
        } => {
            let root = std::fs::read(&root_key)
                .map_err(|e| anyhow::anyhow!("{}: {e}", root_key.display()))?;
            let signed = keys::make_delegation(&root, &issuing_key, env.clock.now(), days)?;
            let text = serde_json::to_string_pretty(&signed)?;
            keys::write_new_file(&path, text.as_bytes(), false)
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
            writeln!(out, "{}", signed.delegation)?;
            let public = public_key_of(&root).map_err(|e| anyhow::anyhow!(e))?;
            if !env.roots.contains(&public) {
                writeln!(
                    out,
                    "NOTE: this program does not know the root key {}: a server and a gateway \
                     built like it will refuse this delegation",
                    to_hex(&public)
                )?;
            }
        }
        DelegationCmd::Install { config, file } => {
            let st = open(&config, env).await?;
            let text = std::fs::read_to_string(&file)
                .map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let d = keys::install_delegation(&st, WHO, &text).await?;
            writeln!(out, "ok: licences may be issued until {}", d.valid_to)?;
        }
    }
    Ok(())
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

async fn serve(config: &ConfigArg, env: &Env) -> anyhow::Result<()> {
    let st = open(config, env).await?;
    let level = tracing::Level::from_str(&st.cfg.log.level).unwrap_or(tracing::Level::INFO);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    if st.key.is_none() {
        tracing::warn!("no issuing key file: no licence will be issued");
    }
    if st.roots.is_empty() {
        tracing::warn!("no licence root key is compiled in: no delegation will be accepted");
    }
    let listener = tokio::net::TcpListener::bind(&st.cfg.listen).await?;
    tracing::info!(listen = %st.cfg.listen, base = %st.cfg.base_path, "licensing server serving");
    axum::serve(
        listener,
        router(st.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    st.pool.close().await;
    tracing::info!("licensing server stopped");
    Ok(())
}
