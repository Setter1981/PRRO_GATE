//! `maria304-tap run`     — the tap, in this console (Ctrl+C stops it gracefully).
//! `maria304-tap status`  — what the heartbeat says.
//! `maria304-tap frames`  — a spool file back into Maria frames (offline).
//! `maria304-tap service` — the tap as a Windows service (install / uninstall / run).

use std::ffi::OsString;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use maria304_tap::frames;
use maria304_tap::heartbeat;
use maria304_tap::stop::Stop;
use maria304_tap::tap::{self, Config, Tap};
use serde_json::Value;

const USAGE: &str = "\
usage: maria304-tap run --device HOST:PORT --spool DIR [--listen IP:PORT] [--connect-timeout-ms N]
                        [--heartbeat-dir DIR]
       maria304-tap status --spool DIR [--json]
       maria304-tap frames --spool FILE [--spool FILE ...] [--json]
       maria304-tap service install --device HOST:PORT --spool DIR [--listen IP:PORT]
                                    [--connect-timeout-ms N] [--heartbeat-dir DIR] [--name NAME]
       maria304-tap service uninstall [--name NAME]
       maria304-tap --version

  run      Listens on --listen (default 127.0.0.1:9104, loopback only). For each client (1C)
           opens one connection to the Maria-304 at --device and passes the bytes both ways
           unchanged; one client at a time. A copy of every read goes to
           DIR\\frames-YYYYMMDD.jsonl (the cashier's password hidden), the heartbeat to
           DIR\\maria304-tap.heartbeat.json. Ctrl+C stops it gracefully.
  status   Prints the heartbeat: alive or not, connected or not, counters, the last error.
           Exit 0 when the tap is alive, 3 when not (stopped, stale, never ran).
  frames   OFFLINE: reads spool files (in the order given) and prints one line per Maria
           frame: time, connection, direction, command, CRC, the rest as text and hex.
  service  Windows only, from an administrator's prompt: install registers the tap as a
           service (starts with Windows, restarted after a crash) with these settings; start
           it with `sc start NAME`. uninstall stops it gracefully and removes it. The spool
           stays. Default NAME: PrroMaria304Tap.
  --version  Which build this is (version+commit, `.dirty` if built from changed sources,
           `+unknown` if built outside git) and the target it was built for.

  --connect-timeout-ms  how long the device may take to accept a connection (default 5000)
  --heartbeat-dir       ALSO write the heartbeat to DIR\\maria304-tap.heartbeat.json: the
                        companions folder the gateway reads, e.g.
                        %ProgramData%\\PrroWebCheckTee\\companions (created if missing). The
                        spool folder's copy stays; `status` reads that one.
  --json                one JSON object per line (frames) / the heartbeat file as it is (status)
";

/// The service's name when none is given.
const DEFAULT_SERVICE_NAME: &str = "PrroMaria304Tap";
/// A heartbeat older than this means the tap is not running (3 × the write interval).
const STALE_AFTER: Duration = Duration::from_secs(3 * 10);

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

#[derive(Default)]
struct Options {
    listen: Option<String>,
    device: Option<String>,
    spool: Vec<PathBuf>,
    heartbeat_dir: Option<PathBuf>,
    connect_timeout_ms: Option<u64>,
    name: Option<String>,
    json: bool,
}

fn value_of<'a>(rest: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a String, String> {
    rest.next()
        .ok_or_else(|| format!("{flag} needs a value\n\n{USAGE}"))
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--json" => options.json = true,
            "--listen" => options.listen = Some(value_of(&mut rest, arg)?.clone()),
            "--device" => options.device = Some(value_of(&mut rest, arg)?.clone()),
            "--spool" => options.spool.push(PathBuf::from(value_of(&mut rest, arg)?)),
            "--heartbeat-dir" => {
                options.heartbeat_dir = Some(PathBuf::from(value_of(&mut rest, arg)?));
            }
            "--name" => options.name = Some(value_of(&mut rest, arg)?.clone()),
            "--connect-timeout-ms" => {
                let text = value_of(&mut rest, arg)?;
                let ms = text
                    .parse::<u64>()
                    .ok()
                    .filter(|ms| (1..=600_000).contains(ms))
                    .ok_or_else(|| {
                        format!("--connect-timeout-ms {text}: a number of milliseconds, 1..600000")
                    })?;
                options.connect_timeout_ms = Some(ms);
            }
            other => return Err(format!("unexpected argument {other}\n\n{USAGE}")),
        }
    }
    Ok(options)
}

fn dispatch(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        Some("run") => run_command(&parse(&args[1..])?),
        Some("status") => status_command(&parse(&args[1..])?),
        Some("frames") => frames_command(&parse(&args[1..])?),
        Some("service") => service_command(&args[1..]),
        Some("--version") if args.len() == 1 => {
            let _ = writeln!(
                std::io::stdout(),
                "maria304-tap {} ({})",
                maria304_tap::BUILD_IDENTITY,
                maria304_tap::BUILD_TARGET
            );
            Ok(ExitCode::SUCCESS)
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// A folder given on the command line. No Windows path holds a double quote; one at the end
/// is what cmd leaves of `"C:\…\"`: the backslash before the closing quote escapes it (and
/// whatever follows on the line joins the same argument).
fn check_folder(flag: &str, dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err(format!("{flag}: an empty folder name"));
    }
    if dir.to_string_lossy().contains('"') {
        return Err(format!(
            "{flag} {}: a folder name cannot hold a double quote - in cmd, a backslash right \
             before the closing quote (\"C:\\...\\\") escapes it: leave that last backslash out",
            dir.display()
        ));
    }
    Ok(())
}

/// The tap's settings from the command line, checked.
fn tap_config(options: &Options) -> Result<Config, String> {
    let listen_text = options.listen.as_deref().unwrap_or(tap::DEFAULT_LISTEN);
    let listen: SocketAddr = listen_text
        .parse()
        .map_err(|_| format!("--listen {listen_text}: expected IP:PORT, e.g. 127.0.0.1:9104"))?;
    let device = options
        .device
        .as_deref()
        .ok_or_else(|| format!("--device HOST:PORT is required\n\n{USAGE}"))?;
    let port_ok = device
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0));
    if !port_ok {
        return Err(format!(
            "--device {device}: expected HOST:PORT, the address 1C uses now (tcp://HOST:PORT)"
        ));
    }
    if device.parse::<SocketAddr>().ok() == Some(listen) {
        return Err(format!(
            "--device {device} is the tap's own --listen address: it would talk to itself"
        ));
    }
    let [spool] = options.spool.as_slice() else {
        return Err(format!("exactly one --spool DIR is required\n\n{USAGE}"));
    };
    check_folder("--spool", spool)?;
    if let Some(dir) = &options.heartbeat_dir {
        check_folder("--heartbeat-dir", dir)?;
    }
    let mut config = Config::new(device, spool.clone());
    config.heartbeat_dir.clone_from(&options.heartbeat_dir);
    config.listen = listen.to_string();
    if let Some(ms) = options.connect_timeout_ms {
        config.connect_timeout = Duration::from_millis(ms);
    }
    Ok(config)
}

fn run_command(options: &Options) -> Result<ExitCode, String> {
    let config = tap_config(options)?;
    let mut err = std::io::stderr();
    let stop = Stop::new();
    let on_signal = stop.clone();
    if let Err(e) = ctrlc::set_handler(move || on_signal.request()) {
        let _ = writeln!(
            err,
            "maria304-tap: Ctrl+C cannot be caught ({e}); a Ctrl+C will end the tap abruptly"
        );
    }
    let tap = Tap::start_with(config.clone(), stop.clone())
        .map_err(|e| format!("maria304-tap: cannot start: {e}"))?;
    match tap.local_addr(Duration::from_secs(3)) {
        Some(address) => {
            let _ = writeln!(
                err,
                "maria304-tap: listening on {address} -> device {}; spool {}. Ctrl+C stops.",
                config.device,
                config.spool_dir.display()
            );
        }
        None => {
            let _ = writeln!(
                err,
                "maria304-tap: not listening yet (it keeps trying; see `status`)"
            );
        }
    }
    stop.wait();
    let report = tap.stop();
    let _ = writeln!(
        err,
        "maria304-tap: stopped (connection closed: {}, spool flushed: {})",
        report.session_closed, report.spool_flushed
    );
    Ok(ExitCode::SUCCESS)
}

fn status_command(options: &Options) -> Result<ExitCode, String> {
    let [dir] = options.spool.as_slice() else {
        return Err(format!("status needs exactly one --spool DIR\n\n{USAGE}"));
    };
    let path = heartbeat::path(dir);
    let mut out = std::io::stdout().lock();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            let _ = writeln!(
                out,
                "maria304-tap: NOT RUNNING here - no heartbeat {} ({e}): the tap has not run with \
                 this spool folder, or cannot write to it",
                path.display()
            );
            return Ok(ExitCode::from(3));
        }
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        let _ = writeln!(
            out,
            "maria304-tap: the heartbeat {} cannot be read (being rewritten? try again)",
            path.display()
        );
        return Ok(ExitCode::from(3));
    };
    if options.json {
        let _ = writeln!(out, "{text}");
    } else {
        let _ = write!(out, "{}", summary(&value));
    }
    let alive = matches!(state(&value), State::Alive(_));
    Ok(if alive {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    })
}

enum State {
    Alive(u64),
    Stopped,
    Stale(Option<u64>),
}

fn state(value: &Value) -> State {
    if value["counters"]["stopped"].as_u64() == Some(1) {
        return State::Stopped;
    }
    let age = value["updated_at"]
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| {
            let seconds = chrono::Utc::now()
                .signed_duration_since(t.with_timezone(&chrono::Utc))
                .num_seconds();
            // A time in the future (clock set back) counts as fresh.
            u64::try_from(seconds).unwrap_or(0)
        });
    match age {
        Some(age) if age <= STALE_AFTER.as_secs() => State::Alive(age),
        other => State::Stale(other),
    }
}

fn summary(value: &Value) -> String {
    let text = |v: &Value| v.as_str().map_or_else(|| "?".to_owned(), str::to_owned);
    let count = |name: &str| value["counters"][name].as_u64().unwrap_or(0);
    let headline = match state(value) {
        State::Alive(age) => format!("ALIVE (heartbeat {age} s ago)"),
        State::Stopped => format!("STOPPED cleanly at {}", text(&value["updated_at"])),
        State::Stale(Some(age)) => {
            format!("NOT RUNNING - last heartbeat {age} s ago (killed, crashed or hung)")
        }
        State::Stale(None) => "NOT RUNNING - the heartbeat has no valid time".to_owned(),
    };
    let listening = match value["listening"].as_str() {
        Some(address) => format!("listening on {address}"),
        None => "NOT listening (see the last error)".to_owned(),
    };
    let client = if value["connected"].as_bool() == Some(true) {
        format!("1C connected (connection {})", value["current_conn"])
    } else {
        "none connected".to_owned()
    };
    let copy = match value["heartbeat_copy"].as_str() {
        Some(dir) => format!(
            "{dir} ({} failed writes)",
            count("heartbeat_copy_writes_failed")
        ),
        None => "none".to_owned(),
    };
    let last_error = value["last_errors"]
        .as_array()
        .and_then(|errors| errors.last())
        .map_or_else(
            || "none".to_owned(),
            |e| {
                format!(
                    "{} {}: {}",
                    text(&e["at"]),
                    text(&e["kind"]),
                    text(&e["text"])
                )
            },
        );
    format!(
        "maria304-tap {} (pid {}): {headline}\n\
         started:       {}\n\
         listen:        {} - {listening}\n\
         device:        {}\n\
         spool:         {}\n\
         client:        {client}\n\
         connections:   {} served, {} refused (a second client), {} device unreachable\n\
         bytes:         1C -> device {}, device -> 1C {}\n\
         spool records: {} written, {} dropped\n\
         heartbeat copy: {copy}\n\
         last error:    {last_error}\n",
        text(&value["version"]),
        value["pid"],
        text(&value["started_at"]),
        text(&value["listen"]),
        text(&value["device"]),
        text(&value["spool"]),
        count("connections"),
        count("refused_second_client"),
        count("device_unreachable"),
        count("bytes_c2d"),
        count("bytes_d2c"),
        count("records_written"),
        count("records_dropped"),
    )
}

fn frames_command(options: &Options) -> Result<ExitCode, String> {
    if options.spool.is_empty() {
        return Err(format!("frames needs --spool FILE\n\n{USAGE}"));
    }
    let report = frames::read_files(&options.spool).map_err(|e| e.to_string())?;
    let mut out = std::io::stdout().lock();
    for line in &report.lines {
        let written = if options.json {
            writeln!(out, "{}", line.render_json())
        } else {
            writeln!(out, "{}", line.render_text())
        };
        if written.is_err() {
            // The reader of our output went away (`| head`): nothing more to do.
            return Ok(ExitCode::SUCCESS);
        }
    }
    if report.unreadable_lines > 0 {
        let _ = writeln!(
            std::io::stderr(),
            "{} spool line(s) could not be read and were skipped (a line torn by a power loss?)",
            report.unreadable_lines
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// A service name the service manager and a command line both take as it is.
fn check_name(name: &str) -> Result<(), String> {
    let usable = !name.is_empty()
        && name.len() <= 80
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if usable {
        Ok(())
    } else {
        Err(format!(
            "service name {name:?}: 1-80 latin letters, digits, '-', '_' or '.'"
        ))
    }
}

/// The arguments the service manager starts the program with: one item per argument, each
/// quoted by the service manager's crate as it needs (a path with spaces stays one argument).
/// `spool` and `heartbeat_dir` are absolute.
fn service_arguments(
    name: &str,
    config: &Config,
    spool: &Path,
    heartbeat_dir: Option<&Path>,
) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = [
        "service",
        "run",
        "--name",
        name,
        "--listen",
        config.listen.as_str(),
        "--device",
        config.device.as_str(),
        "--spool",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    arguments.push(spool.as_os_str().to_os_string());
    arguments.push(OsString::from("--connect-timeout-ms"));
    arguments.push(OsString::from(
        config.connect_timeout.as_millis().to_string(),
    ));
    if let Some(dir) = heartbeat_dir {
        arguments.push(OsString::from("--heartbeat-dir"));
        arguments.push(dir.as_os_str().to_os_string());
    }
    arguments
}

fn service_command(args: &[String]) -> Result<ExitCode, String> {
    let (action, rest) = args
        .split_first()
        .ok_or_else(|| format!("service needs install | uninstall | run\n\n{USAGE}"))?;
    let options = parse(rest)?;
    let name = options
        .name
        .clone()
        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_owned());
    check_name(&name)?;
    match action.as_str() {
        "install" => {
            let config = tap_config(&options)?;
            // The service starts in the system folder: the spool must be an absolute path.
            let spool = std::path::absolute(&config.spool_dir)
                .map_err(|e| format!("--spool {}: {e}", config.spool_dir.display()))?;
            let heartbeat_dir = config
                .heartbeat_dir
                .as_ref()
                .map(|dir| {
                    std::path::absolute(dir)
                        .map_err(|e| format!("--heartbeat-dir {}: {e}", dir.display()))
                })
                .transpose()?;
            let arguments = service_arguments(&name, &config, &spool, heartbeat_dir.as_deref());
            service_install(&name, &arguments, &config, &spool)?;
            let _ = writeln!(
                std::io::stdout(),
                "Service {name} installed (starts with Windows, restarted after a crash). \
                 Start it: sc start {name}"
            );
            Ok(ExitCode::SUCCESS)
        }
        "uninstall" => {
            service_uninstall(&name)?;
            let _ = writeln!(
                std::io::stdout(),
                "Service {name} stopped and removed. The spool is left where it was."
            );
            Ok(ExitCode::SUCCESS)
        }
        "run" => {
            let config = tap_config(&options)?;
            service_run(&name, config)?;
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!(
            "service {other}: expected install | uninstall | run\n\n{USAGE}"
        )),
    }
}

#[cfg(windows)]
fn service_install(
    name: &str,
    arguments: &[OsString],
    config: &Config,
    spool: &Path,
) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("where is this program? {e}"))?;
    let description = format!(
        "Passes 1C's connection to the Maria-304 at {} unchanged and records it. Listen: {}. \
         Spool: {}. To go back: put 1C's old connection string back, then remove this service.",
        config.device,
        config.listen,
        spool.display()
    );
    maria304_tap::service_windows::install(name, &exe, arguments.to_vec(), &description)
}

#[cfg(windows)]
fn service_uninstall(name: &str) -> Result<(), String> {
    maria304_tap::service_windows::uninstall(name, Duration::from_secs(60))
}

#[cfg(windows)]
fn service_run(name: &str, config: Config) -> Result<(), String> {
    maria304_tap::service_windows::run(name, move |stop| match tap::run(config, stop) {
        Ok(_) => 0,
        Err(_) => 1,
    })
}

#[cfg(not(windows))]
fn service_install(_: &str, _: &[OsString], _: &Config, _: &Path) -> Result<(), String> {
    Err("Windows services exist only on Windows; use `maria304-tap run` here".to_owned())
}

#[cfg(not(windows))]
fn service_uninstall(_: &str) -> Result<(), String> {
    Err("Windows services exist only on Windows".to_owned())
}

#[cfg(not(windows))]
fn service_run(_: &str, _: Config) -> Result<(), String> {
    Err("Windows services exist only on Windows; use `maria304-tap run` here".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn the_service_keeps_every_setting_and_runs_with_them_again() {
        let options = parse(&strings(&[
            "--device",
            "10.0.0.5:9100",
            "--spool",
            "spool",
            "--heartbeat-dir",
            "companions",
            "--connect-timeout-ms",
            "700",
        ]))
        .expect("parses");
        let config = tap_config(&options).expect("a config");
        assert_eq!(
            config.heartbeat_dir.as_deref(),
            Some(Path::new("companions"))
        );
        // Absolute, with spaces (as under %ProgramFiles% / %ProgramData%): each stays ONE
        // argument — the service manager's crate quotes it.
        let spool = Path::new("/Program Data/Prro Maria304 Tap/spool");
        let companions = Path::new("/Program Data/Prro WebCheck Tee/companions");
        let arguments: Vec<String> =
            service_arguments("PrroMaria304Tap", &config, spool, Some(companions))
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
        assert_eq!(arguments[..2], ["service", "run"]);
        // What `service run` makes of them when the service manager starts it.
        let again = tap_config(&parse(&arguments[2..]).expect("parses")).expect("a config");
        assert_eq!(again.spool_dir, spool);
        assert_eq!(again.heartbeat_dir.as_deref(), Some(companions));
        assert_eq!(again.device, "10.0.0.5:9100");
        assert_eq!(again.listen, tap::DEFAULT_LISTEN);
        assert_eq!(again.connect_timeout, Duration::from_millis(700));

        // Without the option the service has none.
        let plain = service_arguments("PrroMaria304Tap", &config, spool, None);
        assert!(!plain.iter().any(|argument| argument == "--heartbeat-dir"));
        let again = tap_config(
            &parse(&strings(&["--device", "10.0.0.5:9100", "--spool", "s"])).expect("parses"),
        )
        .expect("a config");
        assert_eq!(again.heartbeat_dir, None);
    }
}
