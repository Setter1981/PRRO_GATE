//! `tls-bridge init` — the bridge's CA and server certificate, made on this computer.
//! `tls-bridge run` — the bridge, in this console (Ctrl+C stops it gracefully).
//! `tls-bridge trust-file add|remove` — the bridge's CA in another program's roots, by hand.
//! `tls-bridge service install|uninstall|run` — the bridge as a Windows service.

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use tls_bridge::bridge::{Bridge, Config, Timeouts};
use tls_bridge::certs::{self, Identity};
use tls_bridge::cli::{self, Options, USAGE};
use tls_bridge::hosts;
use tls_bridge::keep::{self, Keep};
use tls_bridge::log::Log;
use tls_bridge::scope::{self, Upstream, DEFAULT_LISTEN, DEFAULT_LISTEN_WEB, UPSTREAM_NAME};
use tls_bridge::service::Layout;
use tls_bridge::state::{LockError, State};
use tls_bridge::trust::{self, Ours};
use tokio::sync::watch;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(code) => code,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "{message}");
            ExitCode::from(2)
        }
    }
}

fn dispatch(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        Some("init") => init_command(&args[1..]),
        Some("run") => run_command(&args[1..]),
        Some("trust-file") => trust_file_command(&args[1..]),
        Some("service") => service_command(&args[1..]),
        _ => Err(USAGE.to_owned()),
    }
}

fn dir_of(options: &Options) -> PathBuf {
    options.dir.clone().unwrap_or_default()
}

fn init_command(args: &[String]) -> Result<ExitCode, String> {
    let options = cli::parse(args, &[])?;
    let written = certs::init(&dir_of(&options)).map_err(|e| format!("tls-bridge init: {e}"))?;
    let [ca_cert, ca_key, server_cert, server_key] = &written.files;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "wrote {}\n      the CA certificate: the ONLY file the client program needs. Add it to \
         the PEM file of trusted roots that program reads (or let the bridge do it while it \
         runs: --trust-file).\n\
         wrote {}\n\
         wrote {}\n\
         wrote {}\n\
         The two .key files are private keys: they stay in this folder.\n\
         The CA may vouch for {UPSTREAM_NAME} only; the server certificate is for \
         {UPSTREAM_NAME}; ECDSA P-256 / SHA-256; valid until {}.\n\
         NOTHING was installed into the Windows certificate store.",
        ca_cert.display(),
        ca_key.display(),
        server_cert.display(),
        server_key.display(),
        written.valid_until.date(),
    );
    Ok(ExitCode::SUCCESS)
}

/// Everything `run` and the service need, checked before anything listens or any file is
/// touched.
struct Setup {
    config: Config,
    keep: Keep,
}

/// The two listeners' addresses (checked before anything else happens).
fn listeners(options: &Options) -> Result<(SocketAddr, SocketAddr), String> {
    let listen_text = options.listen.as_deref().unwrap_or(DEFAULT_LISTEN);
    let listen = scope::loopback_address("--listen", listen_text)?;
    let web_text = options.listen_web.as_deref().unwrap_or(DEFAULT_LISTEN_WEB);
    let listen_web = scope::loopback_address("--listen-web", web_text)?;
    Ok((listen, listen_web))
}

fn setup(options: &Options, listen: SocketAddr, listen_web: SocketAddr) -> Result<Setup, String> {
    let dir = dir_of(options);
    let identity = Identity::load(&dir)?;
    let trust = match &options.trust_file {
        Some(file) => Some((file.clone(), Ours::Ca(trust::Ca::load(&dir)?))),
        None => None,
    };
    let upstream = Upstream::real()?;
    Ok(Setup {
        config: Config {
            listen,
            listen_web: Some(listen_web),
            // The bridge keeps the hosts line: it may stand only while both listeners are up.
            web_required: options.manage_hosts,
            upstream,
            identity,
            timeouts: Timeouts::default(),
        },
        keep: Keep::new(&dir, trust, options.manage_hosts.then(hosts::system_file)),
    })
}

/// A run's whole life, by hand or as the service: the listeners checked; the folder's lock (if
/// another bridge holds it, this one does not start and touches nothing); the setup; serving.
/// A start that fails after the lock was taken takes out of the two foreign files what an
/// earlier run may have left there — so a service that cannot start (a port taken, its keys
/// unreadable, …) never leaves the name redirected to a port nobody listens on.
fn start_and_serve(
    options: &Options,
    stopped: watch::Receiver<bool>,
    log: &Arc<Log>,
) -> Result<(), String> {
    let (listen, listen_web) = listeners(options)?;
    let dir = dir_of(options);
    let _lock = match State::of_bridge(&dir).lock() {
        Ok(lock) => lock,
        Err(LockError::Busy) => {
            return Err(format!(
                "another tls-bridge already runs with the folder {} (the service?): this one does \
                 not start and touches nothing",
                dir.display()
            ))
        }
        Err(LockError::Other(why)) => {
            return Err(format!(
                "cannot take the folder's lock ({why}); nothing was touched. As the service: run \
                 the install again (it gives the service its state folder)"
            ))
        }
    };
    let served =
        setup(options, listen, listen_web).and_then(|setup| serve(setup, stopped, Arc::clone(log)));
    if let Err(why) = &served {
        if options.trust_file.is_some() || options.manage_hosts {
            log.line(&format!(
                "the start failed ({why}): taking out what an earlier run may have left in the \
                 two files"
            ));
            let (keep, note) =
                Keep::after_failed_start(&dir, options.trust_file.as_deref(), options.manage_hosts);
            if let Some(note) = note {
                log.line(&note);
            }
            keep.undo(log);
        }
    }
    served
}

/// Binds (nothing else happens if that fails), puts the two files in, serves until `stopped`,
/// takes the files out, drains.
fn serve(setup: Setup, stopped: watch::Receiver<bool>, log: Arc<Log>) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start: {e}"))?;
    runtime.block_on(async {
        let bridge = Bridge::bind(setup.config, Arc::clone(&log))
            .await
            .map_err(|e| format!("cannot start: {e}"))?;
        let files = tokio::spawn(Arc::new(setup.keep).run(stopped.clone(), Arc::clone(&log)));
        bridge.serve(stopped).await;
        let _ = files.await;
        Ok(())
    })
}

fn run_command(args: &[String]) -> Result<ExitCode, String> {
    let options = cli::parse(args, cli::RUN)?;
    listeners(&options).map_err(|e| format!("tls-bridge run: {e}"))?;
    let log = Arc::new(Log::open(options.log.as_deref(), true).map_err(|e| e.to_string())?);
    let (stop, stopped) = watch::channel(false);
    let stop = Arc::new(stop);
    let on_signal = Arc::clone(&stop);
    if let Err(e) = ctrlc::set_handler(move || {
        let _ = on_signal.send_replace(true);
    }) {
        let _ = writeln!(
            std::io::stderr(),
            "tls-bridge: Ctrl+C cannot be caught ({e}); a Ctrl+C will end the bridge abruptly"
        );
    }
    start_and_serve(&options, stopped, &log).map_err(|e| format!("tls-bridge run: {e}"))?;
    drop(stop);
    Ok(ExitCode::SUCCESS)
}

fn trust_file_command(args: &[String]) -> Result<ExitCode, String> {
    let (action, rest) = args
        .split_first()
        .ok_or_else(|| format!("trust-file needs add | remove\n\n{USAGE}"))?;
    let adding = match action.as_str() {
        "add" => true,
        "remove" => false,
        other => {
            return Err(format!(
                "trust-file {other}: expected add | remove\n\n{USAGE}"
            ))
        }
    };
    let options = cli::parse(rest, cli::TRUST_FILE)?;
    let file = options
        .file
        .clone()
        .ok_or_else(|| format!("--file FILE is required\n\n{USAGE}"))?;
    let dir = dir_of(&options);
    let ca = trust::Ca::load(&dir).map_err(|e| format!("tls-bridge trust-file: {e}"))?;
    let state = State::of_bridge(&dir);
    // Never beside a running bridge of the same folder: both would edit the same file.
    let _lock = state.lock().map_err(|e| match e {
        LockError::Busy => format!(
            "tls-bridge trust-file: a tls-bridge runs with the folder {} (the service?) - it keeps \
             the file itself; stop it first",
            dir.display()
        ),
        LockError::Other(why) => format!("tls-bridge trust-file: {why}"),
    })?;
    let edited = if adding {
        trust::add(&file, &ca, &state)
    } else {
        trust::remove(&file, &Ours::Ca(ca), &state)
    };
    let _ = writeln!(
        std::io::stdout(),
        "{}",
        keep::trust_report(&file, &dir, &state, &edited, adding)
    );
    Ok(if keep::trust_done(&edited) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

fn service_command(args: &[String]) -> Result<ExitCode, String> {
    let (action, rest) = args
        .split_first()
        .ok_or_else(|| format!("service needs install | uninstall | run\n\n{USAGE}"))?;
    match action.as_str() {
        "install" => {
            let options = cli::parse(rest, cli::SERVICE_INSTALL)?;
            let layout = Layout::new(
                &dir_of(&options),
                options.log.as_deref(),
                options.trust_file.as_deref(),
                options.manage_hosts,
            )?;
            service_install(&layout).map_err(|e| format!("tls-bridge service install: {e}"))
        }
        "uninstall" => {
            if !rest.is_empty() {
                return Err(format!(
                    "service uninstall takes no arguments (it reads what the service was \
                     installed with)\n\n{USAGE}"
                ));
            }
            service_uninstall().map_err(|e| format!("tls-bridge service uninstall: {e}"))
        }
        "run" => {
            let options = cli::parse(rest, cli::SERVICE_RUN)?;
            if options.log.is_none() {
                return Err(format!("service run needs --log FILE\n\n{USAGE}"));
            }
            service_run(options).map_err(|e| format!("tls-bridge service run: {e}"))
        }
        other => Err(format!(
            "service {other}: expected install | uninstall | run\n\n{USAGE}"
        )),
    }
}

#[cfg(windows)]
fn print_lines(lines: &[String]) {
    let mut out = std::io::stdout().lock();
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

#[cfg(windows)]
fn service_install(layout: &Layout) -> Result<ExitCode, String> {
    let exe = std::env::current_exe().map_err(|e| format!("where is this program? {e}"))?;
    let done = tls_bridge::windows::service::install(&exe, layout)?;
    print_lines(&done);
    Ok(ExitCode::SUCCESS)
}

#[cfg(windows)]
fn service_uninstall() -> Result<ExitCode, String> {
    let log = Log::open(None, true).map_err(|e| e.to_string())?;
    let done = tls_bridge::windows::service::uninstall(&log)?;
    print_lines(&done);
    Ok(ExitCode::SUCCESS)
}

/// The service's body: its journal, the same setup and serving as `run`; the exit code the
/// service manager records (0 stopped as asked, 1 could not start, 3 no journal).
#[cfg(windows)]
fn service_run(options: Options) -> Result<ExitCode, String> {
    use tls_bridge::service::SERVICE_NAME;
    let body: tls_bridge::windows::service::Body = Box::new(move |stopped| {
        let Ok(log) = Log::open(options.log.as_deref(), false) else {
            return 3;
        };
        let log = Arc::new(log);
        log.line(&format!(
            "service {SERVICE_NAME}: started by the service manager"
        ));
        match start_and_serve(&options, stopped, &log) {
            Ok(()) => {
                log.line(&format!("service {SERVICE_NAME}: stopped"));
                0
            }
            Err(e) => {
                log.line(&format!(
                    "service {SERVICE_NAME}: cannot start: {e} (the service manager starts it \
                     again in a few seconds)"
                ));
                1
            }
        }
    });
    tls_bridge::windows::service::run(body)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(windows))]
const NOT_WINDOWS: &str = "Windows services exist only on Windows; use `tls-bridge run` here";

#[cfg(not(windows))]
fn service_install(_: &Layout) -> Result<ExitCode, String> {
    Err(NOT_WINDOWS.to_owned())
}

#[cfg(not(windows))]
fn service_uninstall() -> Result<ExitCode, String> {
    Err(NOT_WINDOWS.to_owned())
}

#[cfg(not(windows))]
fn service_run(_: Options) -> Result<ExitCode, String> {
    Err(NOT_WINDOWS.to_owned())
}
