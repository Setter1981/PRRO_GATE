//! `prro-collector` — the developer's telemetry collector for PRRO gateways.

use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use clap::{Parser, Subcommand};
use prro_collector::config::Config;
use prro_collector::state::{self, DiskProbe, SystemClock};
use prro_collector::{
    admission, auth, channel, export, forced_offline, logfile, pace, router, spawn_loops, store,
    web,
};

#[derive(Parser)]
#[command(
    name = "prro-collector",
    version,
    about = "Telemetry collector for PRRO gateways (observes only)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve ingestion and the pages until SIGINT / SIGTERM.
    Serve {
        #[arg(long)]
        config: PathBuf,
    },
    /// Issue an enrollment key (printed once; only its hash is kept).
    IssueKey {
        #[arg(long)]
        config: PathBuf,
        /// Whom it is for (customer / site).
        #[arg(long)]
        label: String,
    },
    /// Revoke an enrollment key by its id or by the key: every installation enrolled with it
    /// is refused from then on.
    RevokeKey {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        key: String,
    },
    /// Set a problem's status: new, known, fixed (with --fixed-in), ignored.
    SetStatus {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        fingerprint: String,
        #[arg(long)]
        status: String,
        #[arg(long)]
        fixed_in: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Export the aggregates as JSON (to --out, or standard output).
    Export {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        install_id: Option<String>,
        /// Include raw report bodies (large).
        #[arg(long)]
        with_raw: bool,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Name an installation (a PC) as the pages and the reports show it, or clear the name.
    SetLabel {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        install_id: String,
        #[arg(long, conflicts_with = "clear", required_unless_present = "clear")]
        label: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Put a business (by its tax number) into a chain («мережа»), or take it out (--clear).
    /// The chain belongs to the business: deleting an installation leaves it.
    SetChain {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        tax_number: String,
        #[arg(long, conflicts_with = "clear", required_unless_present = "clear")]
        name: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Ask an installation (or every one known now, --all) for more frequent reports for a while:
    /// told to it with every answer, ended by itself.
    SetPace {
        #[arg(long)]
        config: PathBuf,
        /// The full id.
        #[arg(long, conflicts_with = "all", required_unless_present = "all")]
        install_id: Option<String>,
        #[arg(long)]
        all: bool,
        /// A report every so many seconds, from 30 (one at or above the gateway's own interval
        /// changes nothing).
        #[arg(long, value_parser = pace::parse_every)]
        every: u32,
        /// For how long: 90s, 30m, 2h; up to 24h.
        #[arg(long = "for", value_parser = pace::parse_for)]
        lasts: u32,
    },
    /// Take the wish for more frequent reports back: the installation returns to its own interval
    /// with the next answer.
    ClearPace {
        #[arg(long)]
        config: PathBuf,
        /// The full id.
        #[arg(long, conflicts_with = "all", required_unless_present = "all")]
        install_id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Wish another update channel for an installation (or for every one known now, --all): named
    /// in every answer until a report shows it, never again after. Publish the release to the
    /// channel FIRST: the gateway verifies the channel before it switches.
    SetChannel {
        #[arg(long)]
        config: PathBuf,
        /// The full id.
        #[arg(long, conflicts_with = "all", required_unless_present = "all")]
        install_id: Option<String>,
        #[arg(long)]
        all: bool,
        /// The channel: 1 to 32 of a-z, 0-9 and `-`.
        #[arg(long, value_parser = channel::parse)]
        channel: String,
    },
    /// Take a wish for another update channel back while it waits. A PC that has switched already
    /// stays where it is: to move it back, wish the channel it was on.
    ClearChannel {
        #[arg(long)]
        config: PathBuf,
        /// The full id.
        #[arg(long, conflicts_with = "all", required_unless_present = "all")]
        install_id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Send registers offline for a term, though the tax service answers: every register of an
    /// installation (--install-id), one register (--register, wherever it is), or every register
    /// known now (--all, asks for a word). Carried in every answer until a report says it is done
    /// or the term is over; the gateway judges it by its own rules.
    ForceOffline {
        #[arg(long)]
        config: PathBuf,
        /// The full id.
        #[arg(long, conflicts_with = "all", required_unless_present_any = ["all", "register"])]
        install_id: Option<String>,
        /// The register's fiscal number.
        #[arg(long, conflicts_with = "all")]
        register: Option<String>,
        #[arg(long)]
        all: bool,
        /// For how long, from now: 30m, 2h.
        #[arg(long = "for", value_parser = forced_offline::parse_term,
              default_value = forced_offline::DEFAULT_TERM)]
        lasts: u32,
    },
    /// End the forced offline of registers early (named as in force-offline; one not carried out
    /// yet is dropped). The gateway then asks the tax service by itself, and goes online when it
    /// answers. A term ordered at the PC stands.
    ReturnOnline {
        #[arg(long)]
        config: PathBuf,
        /// The full id.
        #[arg(long, conflicts_with = "all", required_unless_present_any = ["all", "register"])]
        install_id: Option<String>,
        /// The register's fiscal number.
        #[arg(long, conflicts_with = "all")]
        register: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Delete everything recorded about one installation (its registers with their numbers and
    /// names included). The chains set with set-chain stay: they belong to the businesses.
    DeleteInstallation {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        install_id: String,
        #[arg(long)]
        yes: bool,
    },
    /// New installations that wait without an enrollment key: list, admit, refuse.
    Installation {
        #[command(subcommand)]
        cmd: InstallationCmd,
    },
    /// The clients whose new installations are admitted without a person.
    Client {
        #[command(subcommand)]
        cmd: ClientCmd,
    },
    /// Read a password from standard input and print the `ui.password_hash` line for it.
    HashPassword {
        #[arg(long, default_value_t = 310_000)]
        iterations: u32,
    },
}

#[derive(Subcommand)]
enum InstallationCmd {
    /// The installations that wait, and the refused ones.
    List {
        #[arg(long)]
        config: PathBuf,
    },
    /// Admit a waiting installation by hand.
    Admit {
        #[arg(long)]
        config: PathBuf,
        /// The install id, or its beginning (at least 4 characters).
        install_id: String,
    },
    /// Refuse a waiting installation for good: only an enrollment key lets it in afterwards.
    Refuse {
        #[arg(long)]
        config: PathBuf,
        /// The install id, or its beginning (at least 4 characters).
        install_id: String,
    },
}

#[derive(Subcommand)]
enum ClientCmd {
    /// Put a client on the list, or set the entry anew (the count starts again).
    Add {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        tax_number: String,
        #[arg(long)]
        label: String,
        /// How many more installations to admit.
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// The last day it admits (YYYY-MM-DD); without it there is none.
        #[arg(long)]
        until: Option<String>,
    },
    /// The list, with what is left of each count.
    List {
        #[arg(long)]
        config: PathBuf,
    },
    /// Take a client off the list (the installations admitted by it stay).
    Remove {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        tax_number: String,
    },
}

/// The admission functions' own reason as the command's error.
fn or_say<T>(r: Result<T, admission::NotDone>) -> anyhow::Result<T> {
    r.map_err(|e| anyhow::anyhow!("{e}"))
}

fn print_cards(title: &str, cards: &[admission::Card]) {
    println!("{title}: {}", cards.len());
    for c in cards {
        let regs: Vec<&str> = c
            .registers
            .iter()
            .map(|r| r.fiscal_number.as_str())
            .collect();
        let businesses: Vec<String> = c
            .businesses
            .iter()
            .map(|b| format!("{} {}", b.tax_number, b.name))
            .collect();
        println!(
            "{}  {} {}  registers [{}]  businesses [{}]  first {}  last {}  asked {}  from {}",
            c.install_id,
            c.version.as_deref().unwrap_or("?"),
            c.platform.as_deref().unwrap_or("?"),
            regs.join(", "),
            businesses.join("; "),
            c.first_seen_at,
            c.last_seen_at,
            c.times_asked,
            c.address.as_deref().unwrap_or("?"),
        );
    }
}

async fn installation_cmd(cmd: InstallationCmd) -> anyhow::Result<()> {
    match cmd {
        InstallationCmd::List { config } => {
            let (_, pool) = open(&config).await?;
            print_cards("waiting", &admission::cards(&pool, "waiting").await?);
            print_cards("refused", &admission::cards(&pool, "refused").await?);
        }
        InstallationCmd::Admit { config, install_id } => {
            let (cfg, pool) = open(&config).await?;
            let id = or_say(admission::admit(&pool, &cfg.silence, &install_id).await?)?;
            println!("admitted {id}\n(its gateway learns it with its next pulse)");
        }
        InstallationCmd::Refuse { config, install_id } => {
            let (_, pool) = open(&config).await?;
            let id = or_say(admission::refuse(&pool, &install_id, chrono::Utc::now()).await?)?;
            println!("refused {id}");
        }
    }
    Ok(())
}

async fn client_cmd(cmd: ClientCmd) -> anyhow::Result<()> {
    match cmd {
        ClientCmd::Add {
            config,
            tax_number,
            label,
            count,
            until,
        } => {
            let (_, pool) = open(&config).await?;
            let now = chrono::Utc::now();
            or_say(
                admission::client_add(&pool, &tax_number, &label, count, until.as_deref(), now)
                    .await?,
            )?;
            println!("ok (a PC of theirs that waits already is admitted with its next card)");
        }
        ClientCmd::List { config } => {
            let (cfg, pool) = open(&config).await?;
            let today = prro_collector::util::local_day(
                chrono::Utc::now(),
                store::tz_of(&cfg.alerts.time_zone),
            );
            for c in admission::clients(&pool).await? {
                let state = match c.state(&today) {
                    admission::ClientState::Open => "open",
                    admission::ClientState::Spent => "SPENT: the next PC waits",
                    admission::ClientState::Over => "OVER: the next PC waits",
                };
                println!(
                    "{}  {}  left {} of {}  until {}  {state}",
                    c.tax_number,
                    c.label,
                    c.left,
                    c.may_admit,
                    c.until.as_deref().unwrap_or("-"),
                );
            }
        }
        ClientCmd::Remove { config, tax_number } => {
            let (_, pool) = open(&config).await?;
            or_say(admission::client_remove(&pool, &tax_number).await?)?;
            println!("removed");
        }
    }
    Ok(())
}

fn init_logging(cfg: &Config) -> anyhow::Result<()> {
    let level = tracing::Level::from_str(&cfg.log.level).unwrap_or(tracing::Level::INFO);
    let builder = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false);
    match &cfg.log.file {
        Some(path) => {
            let file =
                logfile::RotatingFile::open(path, cfg.log.max_file_bytes, cfg.log.keep_files)?;
            builder.with_writer(Mutex::new(file)).init();
        }
        None => builder.with_writer(std::io::stderr).init(),
    }
    Ok(())
}

async fn open(config: &Path) -> anyhow::Result<(Config, sqlx::SqlitePool)> {
    let cfg = Config::load(config)?;
    let pool = state::open_db(&cfg.database).await?;
    Ok((cfg, pool))
}

/// A command for every register known: how many, and `word` typed on standard input — or nothing
/// happens.
async fn confirm_all(pool: &sqlx::SqlitePool, word: &str) -> anyhow::Result<()> {
    let n = forced_offline::count(pool, forced_offline::Which::default()).await?;
    eprintln!("EVERY register of every installation: {n}. Type {word} to go on:");
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    anyhow::ensure!(line.trim() == word, "not confirmed: nothing was changed");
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Serve { config } => {
            let cfg = Config::load(&config)?;
            init_logging(&cfg)?;
            let pool = state::open_db(&cfg.database).await?;
            let st = state::build(
                cfg.clone(),
                pool,
                cfg.database.clone(),
                Arc::new(SystemClock),
                DiskProbe::Real(state::db_dir(&cfg.database)),
            );
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            spawn_loops(st.clone(), stop_rx);
            let listener = tokio::net::TcpListener::bind(&cfg.listen).await?;
            tracing::info!(listen = %cfg.listen, base = %cfg.base_path, telegram = cfg.telegram.enabled(), "collector serving");
            axum::serve(
                listener,
                router(st.clone()).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_signal())
            .await?;
            let _ = stop_tx.send(true);
            st.pool.close().await;
            tracing::info!("collector stopped");
        }
        Cmd::IssueKey { config, label } => {
            let (_, pool) = open(&config).await?;
            let (id, key) = auth::issue_key(&pool, &label, chrono::Utc::now()).await?;
            println!("id {id}\n{key}\n(put it in the gateway's [telemetry] enrollment_key; it is not shown again)");
        }
        Cmd::RevokeKey { config, key } => {
            let (_, pool) = open(&config).await?;
            if let Some(label) = auth::reserved_row(&pool, &key).await? {
                anyhow::bail!(
                    "{key} is no key but the reserved row \"{label}\": revoking it would cut off \
                     every installation admitted that way (one installation: delete-installation)"
                );
            }
            anyhow::ensure!(
                auth::revoke_key(&pool, &key, chrono::Utc::now()).await?,
                "no such live key"
            );
            println!("revoked");
        }
        Cmd::SetStatus {
            config,
            fingerprint,
            status,
            fixed_in,
            note,
        } => {
            let (_, pool) = open(&config).await?;
            anyhow::ensure!(
                store::set_problem_status(
                    &pool,
                    &fingerprint,
                    &status,
                    fixed_in.as_deref(),
                    note.as_deref()
                )
                .await?,
                "no such problem, a bad status, or 'fixed' without --fixed-in"
            );
            println!("ok");
        }
        Cmd::Export {
            config,
            install_id,
            with_raw,
            out,
        } => {
            let (_, pool) = open(&config).await?;
            let value = export::export(&pool, install_id.as_deref(), with_raw).await?;
            let text = serde_json::to_string_pretty(&value)?;
            match out {
                Some(path) => std::fs::write(path, text)?,
                None => std::io::stdout().write_all(text.as_bytes())?,
            }
        }
        Cmd::SetLabel {
            config,
            install_id,
            label,
            clear,
        } => {
            let (_, pool) = open(&config).await?;
            let label = if clear { None } else { label };
            anyhow::ensure!(
                store::set_label(&pool, &install_id, label.as_deref()).await?,
                "no such installation"
            );
            println!("ok");
        }
        Cmd::SetChain {
            config,
            tax_number,
            name,
            clear,
        } => {
            let (_, pool) = open(&config).await?;
            let name = if clear { None } else { name };
            anyhow::ensure!(
                store::set_chain(&pool, &tax_number, name.as_deref(), chrono::Utc::now()).await?,
                "not a tax number, or no chain to clear"
            );
            println!("ok");
        }
        // `install_id` is absent only with --all (clap).
        Cmd::SetPace {
            config,
            install_id,
            all: _,
            every,
            lasts,
        } => {
            let (_, pool) = open(&config).await?;
            let n = pace::set(
                &pool,
                install_id.as_deref(),
                every,
                lasts,
                chrono::Utc::now(),
            )
            .await?;
            anyhow::ensure!(n > 0, "no such installation");
            println!("ok, installations: {n}");
        }
        Cmd::ClearPace {
            config,
            install_id,
            all: _,
        } => {
            let (_, pool) = open(&config).await?;
            let n = pace::clear(&pool, install_id.as_deref()).await?;
            anyhow::ensure!(n > 0, "no more frequent reports were asked for");
            println!("ok, installations: {n}");
        }
        Cmd::SetChannel {
            config,
            install_id,
            all: _,
            channel,
        } => {
            let (_, pool) = open(&config).await?;
            let n =
                channel::set(&pool, install_id.as_deref(), &channel, chrono::Utc::now()).await?;
            anyhow::ensure!(n > 0, "no such installation");
            println!("ok, installations: {n}");
        }
        Cmd::ClearChannel {
            config,
            install_id,
            all: _,
        } => {
            let (_, pool) = open(&config).await?;
            let n = channel::clear(&pool, install_id.as_deref()).await?;
            anyhow::ensure!(n > 0, "no wish for another channel is waiting");
            println!("ok, installations: {n}");
        }
        Cmd::ForceOffline {
            config,
            install_id,
            register,
            all,
            lasts,
        } => {
            let (_, pool) = open(&config).await?;
            let which = forced_offline::Which {
                install_id: install_id.as_deref(),
                fiscal_number: register.as_deref(),
            };
            if all {
                confirm_all(&pool, "OFFLINE").await?;
            }
            let n = forced_offline::force(&pool, which, lasts, chrono::Utc::now()).await?;
            anyhow::ensure!(n > 0, "no such register");
            println!("ok, registers: {n}");
        }
        Cmd::ReturnOnline {
            config,
            install_id,
            register,
            all,
        } => {
            let (_, pool) = open(&config).await?;
            let which = forced_offline::Which {
                install_id: install_id.as_deref(),
                fiscal_number: register.as_deref(),
            };
            if all {
                confirm_all(&pool, "RETURN").await?;
            }
            let n = forced_offline::end(&pool, which, chrono::Utc::now()).await?;
            anyhow::ensure!(n > 0, "no such register");
            println!("ok, registers: {n}");
        }
        Cmd::DeleteInstallation {
            config,
            install_id,
            yes,
        } => {
            anyhow::ensure!(
                yes,
                "add --yes: this deletes the installation's data for good"
            );
            let (_, pool) = open(&config).await?;
            anyhow::ensure!(
                store::delete_installation(&pool, &install_id).await?,
                "no such installation"
            );
            println!("deleted");
        }
        Cmd::Installation { cmd } => installation_cmd(cmd).await?,
        Cmd::Client { cmd } => client_cmd(cmd).await?,
        Cmd::HashPassword { iterations } => {
            eprintln!("password (one line on standard input):");
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            let pw = line.trim_end_matches(['\r', '\n']);
            anyhow::ensure!(pw.len() >= 10, "use at least 10 characters");
            println!(
                "password_hash = \"{}\"",
                web::hash_password(pw, iterations.max(10_000))
            );
        }
    }
    Ok(())
}
