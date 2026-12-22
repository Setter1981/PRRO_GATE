//! `maria304-mirror translate …` — show what a recorded day would send to the gateway.
//! `maria304-mirror run …`       — send it, and journal what the gateway answered.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use maria304_driver::session::canonical::PaymentTarget;
use maria304_driver::session::receipt::TaxGroup;
use maria304_mirror::heartbeat::{self, Heartbeat};
use maria304_mirror::run::{self, Config, HttpGateway, Retry, Runner};
use maria304_mirror::spool;
use serde_json::json;

const USAGE: &str = "\
usage: maria304-mirror translate [options] <spool folder | spool files...>
       maria304-mirror run --state FILE --journal FILE [--follow] [--heartbeat-dir DIR] [options]
                           <spool folder | spool files...>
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

options:
  --device-map HOST:PORT=TEST  the device as the spool's `open` event names it -> the gateway's
                               TEST register (repeatable; an unlisted device is never mirrored)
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

fn run_command(options: &Options, out: &mut dyn Write) -> Result<(), String> {
    let missing = |what: &str| format!("run needs {what}\n\n{USAGE}");
    let state = options
        .state
        .as_deref()
        .ok_or_else(|| missing("--state FILE"))?;
    let journal = options
        .journal
        .as_deref()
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
    if options.paths.is_empty() {
        return Err(missing("a spool folder or spool files"));
    }
    let mut gateway = HttpGateway::new(options.gateways.clone(), Duration::from_secs(120));
    let Some(dir) = options.heartbeat_dir.as_deref() else {
        return run_loop(options, &mut gateway, state, journal, None, out);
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
    let result = run_loop(options, &mut gateway, state, journal, Some(&heartbeat), out);
    drop(ticker);
    // A run that ends by itself — one pass done, or stopped by an error (already recorded
    // with its kind) — says so. A killed mirror just goes stale.
    heartbeat.stop();
    result
}

fn run_loop(
    options: &Options,
    gateway: &mut HttpGateway,
    state: &Path,
    journal: &Path,
    heartbeat: Option<&Heartbeat>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let mut verified = BTreeSet::new();
    let mut from_now = options.from_now;
    loop {
        let files = files(&options.paths).inspect_err(|e| {
            if let Some(heartbeat) = heartbeat {
                heartbeat.error(heartbeat::kind::SPOOL_READ_FAILED, e);
            }
        })?;
        let mut runner = Runner {
            gateway: &mut *gateway,
            config: &options.config,
            retry: Retry::default(),
            state_path: state,
            journal_path: journal,
            verified: &mut verified,
            heartbeat,
        };
        if std::mem::take(&mut from_now) {
            let left_out = runner.start_from_now(&files).map_err(|e| e.to_string())?;
            if let Some(operations) = left_out {
                let line = json!({"from_now": {"operations_left_out": operations}});
                writeln!(out, "{line}").map_err(|e| e.to_string())?;
            }
        }
        let counts = runner.pass(&files).map_err(|e| e.to_string())?;
        // While following, an idle pass prints nothing; a single pass always reports.
        if !counts.is_empty() || !options.follow {
            writeln!(out, "{}", json!({"pass": counts.to_json()})).map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
        if !options.follow {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}
