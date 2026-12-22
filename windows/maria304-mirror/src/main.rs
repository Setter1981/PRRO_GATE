//! `maria304-mirror translate …` — show what a recorded day would send to the gateway.
//! `maria304-mirror run …`       — send it, and journal what the gateway answered.
//! `maria304-mirror service …`   — `run --follow` as a Windows service (src/service.rs).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use maria304_driver::session::canonical::PaymentTarget;
use maria304_driver::session::receipt::TaxGroup;
use maria304_mirror::heartbeat::{self, Heartbeat};
use maria304_mirror::run::{self, Config, HttpGateway, Retry, Runner, Settings};
use maria304_mirror::service;
use maria304_mirror::spool;
use serde_json::json;

const USAGE: &str = "\
usage: maria304-mirror translate [options] <spool folder | spool files...>
       maria304-mirror run --state FILE --journal FILE [--follow] [--heartbeat-dir DIR] [options]
                           <spool folder | spool files...>
       maria304-mirror service install --name NAME [--log-dir DIR] -- <the options of run>
                                       <spool folder>
       maria304-mirror service uninstall --name NAME [--wait-seconds N]
       maria304-mirror --version

  translate  Reads the tap's spool (frames-YYYYMMDD.jsonl) and prints what each operation 1C made
             on the device would send to the gateway, or why it would not. Sends nothing.
  run        Sends every operation not yet sent, in order, to the gateway of the TEST register the
             device is mapped to, and appends what the gateway answered, beside what the device
             answered, to the journal. Safe to stop and start again: progress is kept in the state
             file, and an operation sent twice is replayed by the gateway, not issued twice.
             Before its first POST to a register it asks the gateway whether the register is a
             test one and refuses anything else. With --follow it keeps watching the folder (a
             live spool); without it, one pass (a finished day).
  service    Windows: `run --follow` as a service - no window, started with Windows, started again
             after a crash. install registers it (then: sc start NAME); what run prints goes to
             DIR\\maria304-mirror-service-YYYY-MM-DD.log (DIR: --log-dir, else `logs` beside the
             journal; 30 days kept). A gateway that is down, starting or being updated is waited
             for. uninstall stops it (waiting N seconds at most, 90 if not given) and removes it;
             the state file, the journal and the logs stay. From an administrator's prompt.

options:
  --device-map HOST:PORT=TEST  the device as the spool's `open` event names it (a serial one: its
                               port, COM1=TEST) -> the gateway's TEST register (repeatable; an
                               unlisted device is never mirrored)
  --gateway-map TEST=URL       the gateway address of a TEST register (run: one for every
                               register of --device-map)
  --cashier-map NAME=ID        the cashier as 1C logs in on the device (UPAS, the text after the
                               password) -> the cashier on the gateway (repeatable; an unlisted
                               cashier's operations are not mirrored)
  --pay-map FORM=TYPE          device payment form (0..19) -> CASH | CASHLESS_1 | CASHLESS_2 |
                               CASHLESS_3 | FORM:n (repeatable; form 0 is CASH unless given)
  --tax-map LETTERS=GROUP      a line's tax letters, Cyrillic А..З, in calculation order (БА: Б is
                               calculated first, then А - the order NLPR gives, else the line's;
                               - for none) -> the gateway's tax group number (repeatable)
  --summary                    translate only: print only the counts, and what is to be mapped (the
                               cashier names, tax letters and payment forms seen) - no receipt
                               content
  --follow                     run only: keep watching the folder, once a second
  --from-now                   run only: with no state file yet, leave out everything recorded so
                               far and start after it (a receipt still open goes when it closes);
                               with a state file, no effect: the run goes on from it
  --heartbeat-dir DIR          run only: keep DIR\\maria304-mirror.heartbeat.json up to date (the
                               companions folder the gateway reads, e.g.
                               %ProgramData%\\PrroWebCheckTee\\companions; made if missing): alive,
                               counts, the last errors - no receipt content, no cashier, no tax
                               number
  --version                    which build this is (version+commit, `.dirty` if built from
                               changed sources, `+unknown` if built outside git) and its target
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args, &mut std::io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

#[derive(Default)]
struct Options {
    config: Config,
    gateways: BTreeMap<String, String>,
    summary_only: bool,
    follow: bool,
    from_now: bool,
    state: Option<PathBuf>,
    journal: Option<PathBuf>,
    heartbeat_dir: Option<PathBuf>,
    paths: Vec<String>,
}

fn pair<'a>(flag: &str, value: &'a str) -> Result<(&'a str, &'a str), String> {
    value
        .split_once('=')
        // An empty side names nothing.
        .filter(|(left, right)| !left.trim().is_empty() && !right.trim().is_empty())
        .ok_or_else(|| format!("{flag} {value}: expected LEFT=RIGHT"))
}

/// `-` (no tax letter) or one or two of the Cyrillic capitals А…З.
fn tax_letters(text: &str) -> Option<String> {
    if text == "-" {
        return Some(String::new());
    }
    let letters: Vec<char> = text.chars().collect();
    let known = letters
        .iter()
        .all(|&letter| TaxGroup::from_letter(letter).is_some());
    (known && (1..=2).contains(&letters.len())).then(|| text.to_owned())
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    options.config.maps.payment.insert(0, PaymentTarget::Cash);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = || {
            rest.next()
                .map(String::as_str)
                .ok_or_else(|| format!("{arg} needs a value\n\n{USAGE}"))
        };
        match arg.as_str() {
            "--summary" => options.summary_only = true,
            "--follow" => options.follow = true,
            "--from-now" => options.from_now = true,
            "--state" => options.state = Some(PathBuf::from(value()?)),
            "--journal" => options.journal = Some(PathBuf::from(value()?)),
            "--heartbeat-dir" => options.heartbeat_dir = Some(PathBuf::from(value()?)),
            "--device-map" => {
                let (device, register) = pair(arg, value()?)?;
                options
                    .config
                    .devices
                    .insert(device.to_owned(), register.to_owned());
            }
            "--gateway-map" => {
                let value = value()?;
                let (register, url) = pair(arg, value)?;
                if register.is_empty()
                    || !(url.starts_with("http://") || url.starts_with("https://"))
                {
                    return Err(format!(
                        "--gateway-map {value}: expected TEST=http://HOST:PORT"
                    ));
                }
                options.gateways.insert(register.to_owned(), url.to_owned());
            }
            "--cashier-map" => {
                let (name, id) = pair(arg, value()?)?;
                options
                    .config
                    .cashiers
                    .insert(name.trim().to_owned(), id.to_owned());
            }
            "--pay-map" => {
                let value = value()?;
                let (form, target) = pair(arg, value)?;
                let form = form
                    .parse::<u8>()
                    .ok()
                    .filter(|form| *form <= 19)
                    .ok_or_else(|| format!("--pay-map {value}: the form is a number 0..19"))?;
                let target = PaymentTarget::parse(target).ok_or_else(|| {
                    format!("--pay-map {value}: CASH, CASHLESS_1..3 or FORM:n (1..99)")
                })?;
                options.config.maps.payment.insert(form, target);
            }
            "--tax-map" => {
                let value = value()?;
                let (letters, group) = pair(arg, value)?;
                let letters = tax_letters(letters).ok_or_else(|| {
                    format!(
                        "--tax-map {value}: one or two of the Cyrillic letters А Б В Г Д Е Ж З, or - for none"
                    )
                })?;
                let group = group
                    .parse::<u8>()
                    .map_err(|_| format!("--tax-map {value}: the group is a number"))?;
                options.config.maps.tax.insert(letters, group);
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown option {flag}\n\n{USAGE}"))
            }
            path => options.paths.push(path.to_owned()),
        }
    }
    Ok(options)
}

/// One folder → its spool files; otherwise the files given, in that order.
fn files(paths: &[String]) -> Result<Vec<PathBuf>, String> {
    match paths {
        [] => Err(format!("a spool folder or spool files\n\n{USAGE}")),
        [one] if Path::new(one).is_dir() => {
            spool::spool_files(Path::new(one)).map_err(|e| e.to_string())
        }
        many => Ok(many.iter().map(PathBuf::from).collect()),
    }
}

fn dispatch(args: &[String], out: &mut dyn Write) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("translate") => translate_command(&parse(&args[1..])?, out),
        Some("run") => run_command(&parse(&args[1..])?, out),
        Some("service") => service_command(&args[1..], out),
        Some("--version") if args.len() == 1 => writeln!(
            out,
            "maria304-mirror {} ({})",
            maria304_mirror::BUILD_IDENTITY,
            maria304_mirror::BUILD_TARGET
        )
        .map_err(|e| e.to_string()),
        _ => Err(USAGE.to_owned()),
    }
}

fn translate_command(options: &Options, out: &mut dyn Write) -> Result<(), String> {
    let translated =
        run::translate(&files(&options.paths)?, &options.config).map_err(|e| e.to_string())?;
    if !options.summary_only {
        for line in &translated.lines {
            writeln!(out, "{line}").map_err(|e| e.to_string())?;
        }
    }
    let summary = json!({
        "summary": translated.summary,
        "unreadable_lines": translated.unreadable,
        "to_map": translated.vocabulary,
    });
    writeln!(out, "{summary}").map_err(|e| e.to_string())
}

/// `run`'s options, checked: what `run` and the service start with. `folder` is the first path
/// given (`run` also takes files, see [`files`]).
fn run_settings(options: &Options) -> Result<Settings, String> {
    let missing = |what: &str| format!("run needs {what}\n\n{USAGE}");
    let state = options
        .state
        .clone()
        .ok_or_else(|| missing("--state FILE"))?;
    let journal = options
        .journal
        .clone()
        .ok_or_else(|| missing("--journal FILE"))?;
    if options.config.devices.is_empty() {
        return Err(
            "run needs at least one --device-map HOST:PORT=TEST: without it nothing is ever sent"
                .to_owned(),
        );
    }
    for register in options.config.devices.values() {
        if !options.gateways.contains_key(register) {
            return Err(format!(
                "register {register} has no address: --gateway-map {register}=http://127.0.0.1:PORT"
            ));
        }
    }
    let folder = options
        .paths
        .first()
        .map(PathBuf::from)
        .ok_or_else(|| missing("a spool folder or spool files"))?;
    Ok(Settings {
        gateways: options.gateways.clone(),
        config: options.config.clone(),
        folder,
        state,
        journal,
        heartbeat_dir: options.heartbeat_dir.clone(),
        from_now: options.from_now,
    })
}

/// [`run_settings`] for the service, which follows ONE folder (it need not be there yet).
fn service_settings(options: &Options) -> Result<Settings, String> {
    let settings = run_settings(options)?;
    if options.paths.len() > 1 || settings.folder.is_file() {
        return Err("the service follows one spool folder, not files".to_owned());
    }
    Ok(settings)
}

fn run_command(options: &Options, out: &mut dyn Write) -> Result<(), String> {
    let settings = run_settings(options)?;
    let mut gateway = HttpGateway::new(settings.gateways.clone(), Duration::from_secs(120));
    let Some(dir) = settings.heartbeat_dir.as_deref() else {
        return run_loop(options, &settings, &mut gateway, None, out);
    };
    let heartbeat =
        Heartbeat::new(dir).map_err(|e| format!("--heartbeat-dir {}: {e}", dir.display()))?;
    heartbeat.install_panic_hook();
    // The first beat at once; a write that fails is counted and tried again — a heartbeat
    // never stops the mirror.
    let _ = heartbeat.write();
    let ticker = heartbeat
        .tick_every(heartbeat::EVERY)
        .map_err(|e| format!("the heartbeat thread could not start: {e}"))?;
    let result = run_loop(options, &settings, &mut gateway, Some(&heartbeat), out);
    drop(ticker);
    // A run that ends by itself — one pass done, or stopped by an error (already recorded
    // with its kind) — says so. A killed mirror just goes stale.
    heartbeat.stop();
    result
}

fn run_loop(
    options: &Options,
    settings: &Settings,
    gateway: &mut HttpGateway,
    heartbeat: Option<&Heartbeat>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let mut verified = BTreeSet::new();
    let mut from_now = settings.from_now;
    loop {
        let files = files(&options.paths).inspect_err(|e| {
            if let Some(heartbeat) = heartbeat {
                heartbeat.error(heartbeat::kind::SPOOL_READ_FAILED, e);
            }
        })?;
        let mut runner = Runner {
            gateway: &mut *gateway,
            config: &settings.config,
            retry: Retry::default(),
            state_path: &settings.state,
            journal_path: &settings.journal,
            verified: &mut verified,
            heartbeat,
            stop_requested: &run::never_stopped,
        };
        if std::mem::take(&mut from_now) {
            let left_out = runner.start_from_now(&files).map_err(|e| e.to_string())?;
            if let Some(operations) = left_out {
                writeln!(out, "{}", run::from_now_line(operations)).map_err(|e| e.to_string())?;
            }
        }
        let counts = runner.pass(&files).map_err(|e| e.to_string())?;
        // While following, an idle pass prints nothing; a single pass always reports.
        if !counts.is_empty() || !options.follow {
            writeln!(out, "{}", run::pass_line(&counts)).map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
        if !options.follow {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

// ── service ──────────────────────────────────────────────────────────────

/// `service install | uninstall | run` — `run --follow` as a Windows service (src/service.rs).
/// The same commands, words and exit codes as `windows/webcheck-mirror`'s.
fn service_command(args: &[String], out: &mut dyn Write) -> Result<(), String> {
    let command = service::parse(args).map_err(|e| format!("{e}\n\n{USAGE}"))?;
    match command {
        service::Command::Install {
            name,
            log_dir,
            run_args,
        } => {
            // Refused before anything is registered, exactly as `run` refuses them.
            service_settings(&parse(&run_args)?)?;
            // The service starts in the Windows system folder: its paths must not depend on
            // the folder this command was typed in.
            let run_args = absolute_run_arguments(&run_args)?;
            let settings = service_settings(&parse(&run_args)?)?;
            let log_dir = match log_dir {
                Some(dir) => std::path::absolute(&dir)
                    .map_err(|e| format!("--log-dir {}: {e}", dir.display()))?,
                None => service::default_log_dir(&settings.journal),
            };
            let gateways: Vec<&str> = settings.gateways.values().map(String::as_str).collect();
            let description = format!(
                "Sends the operations the Maria-304 tap recorded in {} to the PRRO gateway at {} \
                 (a test fiscal number); journal {}. Log: {}",
                settings.folder.display(),
                gateways.join(", "),
                settings.journal.display(),
                log_dir.display()
            );
            service_install(
                &name,
                service::launch_arguments(&name, &log_dir, &run_args),
                &description,
            )?;
            writeln!(
                out,
                "SERVICE_INSTALLED OK name={name} log={}\n\
                 It starts with Windows. Start it now: sc start {name}",
                log_dir.display()
            )
            .map_err(|e| e.to_string())
        }
        service::Command::Uninstall { name, wait } => {
            service_uninstall(&name, wait)?;
            writeln!(
                out,
                "SERVICE_UNINSTALLED OK name={name}\n\
                 The state file, the journal and the logs were not touched."
            )
            .map_err(|e| e.to_string())
        }
        service::Command::Run {
            name,
            log_dir,
            run_args,
        } => {
            // Checked here, refused inside the service, where its log can say why: a service
            // has no console. (`service install` checked the same arguments.)
            let settings = parse(&run_args).and_then(|options| service_settings(&options));
            let log_dir = log_dir.or_else(|| {
                settings
                    .as_ref()
                    .ok()
                    .map(|settings| service::default_log_dir(&settings.journal))
            });
            service_run(&name, log_dir, settings)
        }
    }
}

/// `run`'s arguments with every path in them made full (`--state`, `--journal`,
/// `--heartbeat-dir`, the spool folder): a service starts in the Windows system folder, so a
/// path relative to the folder `service install` was typed in would point elsewhere. The
/// arguments have been read by `parse` already, so they hold only its options.
fn absolute_run_arguments(args: &[String]) -> Result<Vec<String>, String> {
    let absolute = |text: &str| -> Result<String, String> {
        std::path::absolute(text)
            .map_err(|e| format!("{text}: {e}"))?
            .into_os_string()
            .into_string()
            .map_err(|_| format!("{text}: its full path is not valid Unicode"))
    };
    let mut made = Vec::with_capacity(args.len());
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--state" | "--journal" | "--heartbeat-dir" => {
                made.push(arg.clone());
                if let Some(path) = rest.next() {
                    made.push(absolute(path)?);
                }
            }
            // `parse`'s other options that take a value: the value as it is.
            "--device-map" | "--gateway-map" | "--cashier-map" | "--pay-map" | "--tax-map" => {
                made.push(arg.clone());
                made.extend(rest.next().cloned());
            }
            flag if flag.starts_with("--") => made.push(arg.clone()),
            folder => made.push(absolute(folder)?),
        }
    }
    Ok(made)
}

#[cfg(windows)]
fn service_install(name: &str, arguments: Vec<OsString>, description: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("where is this program? {e}"))?;
    maria304_mirror::service_windows::install(name, &exe, arguments, description)
}

#[cfg(windows)]
fn service_uninstall(name: &str, wait: Duration) -> Result<(), String> {
    maria304_mirror::service_windows::uninstall(name, wait)
}

#[cfg(windows)]
fn service_run(
    name: &str,
    log_dir: Option<PathBuf>,
    settings: Result<Settings, String>,
) -> Result<(), String> {
    let service_name = name.to_owned();
    maria304_mirror::service_windows::run(name, move |stop| {
        let log = log_dir
            .map(|dir| service::DailyLog::new(dir, service::LOG_PREFIX, service::LOG_KEEP_DAYS));
        let write = |line: &str| {
            if let Some(log) = &log {
                log.line(line);
            }
        };
        service::serve(
            &service_name,
            settings,
            &service::Timing::default(),
            &stop,
            &write,
        )
    })
}

/// What every `service` command answers where there is no Windows service manager.
#[cfg(not(windows))]
const NOT_WINDOWS: &str =
    "Windows services exist only on Windows; use `maria304-mirror run --follow` here";

#[cfg(not(windows))]
fn service_install(_: &str, _: Vec<OsString>, _: &str) -> Result<(), String> {
    Err(NOT_WINDOWS.to_owned())
}

#[cfg(not(windows))]
fn service_uninstall(_: &str, _: Duration) -> Result<(), String> {
    Err(NOT_WINDOWS.to_owned())
}

#[cfg(not(windows))]
fn service_run(_: &str, _: Option<PathBuf>, _: Result<Settings, String>) -> Result<(), String> {
    Err(NOT_WINDOWS.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn install_makes_the_paths_of_run_full_and_leaves_every_other_argument_as_it_is() {
        let here = std::env::current_dir().unwrap();
        let full = |name: &str| here.join(name).to_str().unwrap().to_owned();
        let already_full = full("already full.json");
        let given = strings(&[
            "--follow",
            "--from-now",
            "--state",
            "стан дзеркала.json",
            "--journal",
            &already_full,
            "--heartbeat-dir",
            "companions",
            "--device-map",
            "192.0.2.10:9100=4000000001",
            "--gateway-map",
            "4000000001=http://127.0.0.1:18081",
            "--cashier-map",
            "Касир 1=1234567890",
            "--pay-map",
            "5=FORM:5",
            "--tax-map",
            "БА=4",
            "--summary",
            "spool folder",
        ]);
        let made = absolute_run_arguments(&given).unwrap();

        let expected: Vec<String> = given
            .iter()
            .map(|arg| match arg.as_str() {
                "стан дзеркала.json" | "companions" | "spool folder" => full(arg),
                _ => arg.clone(),
            })
            .collect();
        assert_eq!(made, expected);
        // `run` reads them as it reads the given ones, only with full paths.
        let settings = service_settings(&parse(&made).unwrap()).unwrap();
        assert_eq!(settings.state, here.join("стан дзеркала.json"));
        assert_eq!(settings.journal, here.join("already full.json"));
        assert_eq!(settings.heartbeat_dir, Some(here.join("companions")));
        assert_eq!(settings.folder, here.join("spool folder"));
        assert!(settings.from_now);
        assert_eq!(
            settings.gateways["4000000001"],
            "http://127.0.0.1:18081"
        );
        assert_eq!(settings.config.devices["192.0.2.10:9100"], "4000000001");
        assert_eq!(settings.config.cashiers["Касир 1"], "1234567890");
        assert_eq!(settings.config.maps.tax["БА"], 4);
        assert_eq!(settings.config.maps.payment[&5], PaymentTarget::Form(5));
    }
}
