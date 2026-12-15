//! `link-relay run` — the relay, in this console (Ctrl+C stops it gracefully).
//! `link-relay ctl` — one command to a running relay.

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use link_relay::config::{self, DEFAULT_CONTROL, DEFAULT_LISTEN};
use link_relay::control;
use link_relay::relay::{Config, Relay};
use link_relay::stop::Stop;

const USAGE: &str = "\
usage: link-relay run --upstream HOST:PORT [--listen IP:PORT] [--control IP:PORT] [--log FILE]
       link-relay ctl [--control IP:PORT] COMMAND

  run   Resolves --upstream ONCE, at start (before the hosts file is changed), and relays every
        connection made to --listen (default 127.0.0.1:9443) to it byte for byte, in the mode
        set through --control (default 127.0.0.1:9444). Starts in `pass`. Both addresses must
        be loopback. Refuses an upstream that resolves to this computer (the hosts file already
        sends the name here); --allow-loopback-upstream lifts that (tests only). The log - one
        line per mode change and per connection open / close, never a payload byte - goes to
        stdout and, with --log, is appended to FILE. Ctrl+C stops it: every connection is
        closed, exit 0.
  ctl   Sends COMMAND to the running relay and prints its one-line JSON answer:
          pass | cut | cut-after N | mute-answers | mute-requests | hold | delay MILLISECONDS
          | status
        cut-after N (1..1000): closes every open connection, as cut does; lets the next N new
        connections through, as pass does; accepts and closes every later one, as cut does.
        `status` shows how many are left (\"remaining\").
        Exit 0 = done, 1 = refused by the relay, 2 = no relay there or bad arguments.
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
        Some("run") => run_command(&args[1..]),
        Some("ctl") => ctl_command(&args[1..]),
        _ => Err(USAGE.to_owned()),
    }
}

fn value_of<'a>(rest: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a String, String> {
    rest.next()
        .ok_or_else(|| format!("{flag} needs a value\n\n{USAGE}"))
}

#[derive(Default)]
struct RunOptions {
    listen: Option<String>,
    control: Option<String>,
    upstream: Option<String>,
    log: Option<PathBuf>,
    allow_loopback_upstream: bool,
}

fn parse_run(args: &[String]) -> Result<RunOptions, String> {
    let mut options = RunOptions::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--listen" => options.listen = Some(value_of(&mut rest, arg)?.clone()),
            "--control" => options.control = Some(value_of(&mut rest, arg)?.clone()),
            "--upstream" => options.upstream = Some(value_of(&mut rest, arg)?.clone()),
            "--log" => options.log = Some(PathBuf::from(value_of(&mut rest, arg)?)),
            "--allow-loopback-upstream" => options.allow_loopback_upstream = true,
            other => return Err(format!("unexpected argument {other}\n\n{USAGE}")),
        }
    }
    Ok(options)
}

/// The relay's settings, checked, with the upstream resolved — once, here.
fn relay_config(options: &RunOptions) -> Result<Config, String> {
    let listen_text = options.listen.as_deref().unwrap_or(DEFAULT_LISTEN);
    let listen = config::loopback_address("--listen", listen_text)?;
    let control_text = options.control.as_deref().unwrap_or(DEFAULT_CONTROL);
    let control = config::loopback_address("--control", control_text)?;
    if listen == control && listen.port() != 0 {
        return Err(format!(
            "--listen and --control are both {listen}: they need two ports"
        ));
    }
    let name = options.upstream.as_deref().ok_or_else(|| {
        format!("--upstream HOST:PORT is required, e.g. cabinet.tax.gov.ua:9443\n\n{USAGE}")
    })?;
    let upstream = config::resolve_upstream(name, options.allow_loopback_upstream)?;
    if let Some(own) = upstream.iter().find(|a| **a == listen || **a == control) {
        return Err(format!(
            "--upstream {name} resolves to {own}, the relay's own address: it would connect to \
             itself"
        ));
    }
    let mut config = Config::new(listen, control, name, upstream);
    config.log_file = options.log.clone();
    config.log_stdout = true;
    Ok(config)
}

fn run_command(args: &[String]) -> Result<ExitCode, String> {
    let config = relay_config(&parse_run(args)?)?;
    let stop = Stop::new();
    let on_signal = stop.clone();
    if let Err(e) = ctrlc::set_handler(move || on_signal.request()) {
        let _ = writeln!(
            std::io::stderr(),
            "link-relay: Ctrl+C cannot be caught ({e}); a Ctrl+C will end the relay abruptly"
        );
    }
    let relay = Relay::start(config).map_err(|e| format!("link-relay: cannot start: {e}"))?;
    stop.wait();
    relay.stop();
    Ok(ExitCode::SUCCESS)
}

fn ctl_command(args: &[String]) -> Result<ExitCode, String> {
    let mut control_text = DEFAULT_CONTROL;
    let mut words: Vec<&str> = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--control" {
            control_text = value_of(&mut rest, arg)?.as_str();
        } else {
            words.push(arg.as_str());
        }
    }
    if words.is_empty() {
        return Err(format!("ctl needs a command\n\n{USAGE}"));
    }
    let address: SocketAddr = control_text.parse().map_err(|_| {
        format!("--control {control_text}: expected IP:PORT, e.g. {DEFAULT_CONTROL}")
    })?;
    let answer = control::send(address, &words.join(" "), control::TIMEOUT).map_err(|e| {
        format!("link-relay ctl: no answer from {address} ({e}); is `link-relay run` running?")
    })?;
    let _ = writeln!(std::io::stdout(), "{answer}");
    Ok(if control::answer_is_ok(&answer) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}
