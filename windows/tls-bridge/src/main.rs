//! `tls-bridge init` — the bridge's CA and server certificate, made on this computer.
//! `tls-bridge run` — the bridge, in this console (Ctrl+C stops it gracefully).

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use tls_bridge::bridge::{Bridge, Config, Timeouts};
use tls_bridge::certs::{self, Identity};
use tls_bridge::log::Log;
use tls_bridge::scope::{self, Upstream, DEFAULT_LISTEN, UPSTREAM_NAME, UPSTREAM_PORT};

const USAGE: &str = "\
usage: tls-bridge init --dir FOLDER
       tls-bridge run --dir FOLDER [--listen IP:PORT] [--log FILE]

A STAND tool: lets a client program that speaks at most TLS 1.2 reach the tax service's TEST
server cabinet.tax.gov.ua:9443 (TLS 1.3 only). That name and port are fixed; nothing else is
served.

  init  Makes a local CA (valid for cabinet.tax.gov.ua only) and a server certificate for
        cabinet.tax.gov.ua, and writes them to FOLDER: bridge-ca.pem (the CA certificate, the
        only file the client program needs) and the keys. Refuses if any of its files is
        already there. Installs nothing into any certificate store.
  run   Resolves cabinet.tax.gov.ua ONCE, at start (before the hosts file sends the name to
        this computer), and listens on --listen (default 127.0.0.1:9443, loopback only). A
        client that offers TLS 1.3 is passed through untouched; any other gets TLS 1.2 with the
        certificate from FOLDER, and the bridge talks TLS 1.3 to the test server, checking its
        certificate against this computer's trust store. One line per connection - never a
        payload byte - goes to stderr and, with --log, is appended to FILE. Ctrl+C stops it.

Exit 0 = done, 2 = refused (the reason is printed).
";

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
        _ => Err(USAGE.to_owned()),
    }
}

fn value_of<'a>(rest: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a String, String> {
    rest.next()
        .ok_or_else(|| format!("{flag} needs a value\n\n{USAGE}"))
}

#[derive(Default)]
struct Options {
    dir: Option<PathBuf>,
    listen: Option<String>,
    log: Option<PathBuf>,
}

/// `allowed`: the flags this command takes besides `--dir`.
fn parse(args: &[String], allowed: &[&str]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--dir" => options.dir = Some(PathBuf::from(value_of(&mut rest, arg)?)),
            "--listen" if allowed.contains(&"--listen") => {
                options.listen = Some(value_of(&mut rest, arg)?.clone());
            }
            "--log" if allowed.contains(&"--log") => {
                options.log = Some(PathBuf::from(value_of(&mut rest, arg)?));
            }
            other => return Err(format!("unexpected argument {other}\n\n{USAGE}")),
        }
    }
    if options.dir.is_none() {
        return Err(format!("--dir FOLDER is required\n\n{USAGE}"));
    }
    Ok(options)
}

fn init_command(args: &[String]) -> Result<ExitCode, String> {
    let options = parse(args, &[])?;
    let dir = options.dir.unwrap_or_default();
    let written = certs::init(&dir).map_err(|e| format!("tls-bridge init: {e}"))?;
    let [ca_cert, ca_key, server_cert, server_key] = &written.files;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "wrote {}\n      the CA certificate: the ONLY file the client program needs. Add it to \
         the PEM file of trusted roots that program reads.\n\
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

fn run_command(args: &[String]) -> Result<ExitCode, String> {
    let options = parse(args, &["--listen", "--log"])?;
    let listen_text = options.listen.as_deref().unwrap_or(DEFAULT_LISTEN);
    let listen = scope::loopback_address("--listen", listen_text)?;
    let dir = options.dir.unwrap_or_default();
    let identity = Identity::load(&dir).map_err(|e| format!("tls-bridge run: {e}"))?;
    let upstream = Upstream::real().map_err(|e| format!("tls-bridge run: {e}"))?;
    if upstream.addresses().contains(&listen) {
        return Err(format!(
            "tls-bridge run: {UPSTREAM_NAME}:{UPSTREAM_PORT} resolves to {listen}, the bridge's \
             own address: it would connect to itself"
        ));
    }
    let log = Log::open(options.log.as_deref(), true).map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tls-bridge run: cannot start: {e}"))?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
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
    let config = Config {
        listen,
        upstream,
        identity,
        timeouts: Timeouts::default(),
    };
    runtime.block_on(async {
        let bridge = Bridge::bind(config, Arc::new(log))
            .await
            .map_err(|e| format!("tls-bridge run: cannot start: {e}"))?;
        bridge.serve(stopped).await;
        Ok::<(), String>(())
    })?;
    drop(stop);
    Ok(ExitCode::SUCCESS)
}
