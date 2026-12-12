//! `prro-webcheck-mirror translate …` — show what a recorded day would send to the gateway.
//! `prro-webcheck-mirror run …`       — send it, and journal what the gateway answered.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use prro_webcheck_mirror::heartbeat::{self, Heartbeat};
use prro_webcheck_mirror::run::{spool_files, Counts, HttpGateway, Retry, Runner};
use prro_webcheck_mirror::spool;
use prro_webcheck_mirror::translate::{
    add_in_equivalent, translate, Config, Outcome, Session, Step,
};
use serde_json::{json, Value};

const USAGE: &str = "\
usage: prro-webcheck-mirror translate [options] <spool file>...
       prro-webcheck-mirror run --gateway URL --state FILE --journal FILE [--follow] [options] <spool folder>

  translate  Reads the tee's spool files (calls-YYYYMMDD.jsonl), in the order given, and prints
             what each recorded call would send to the gateway. Sends nothing.
  run        Sends every recorded call not yet sent to the gateway (POST URL/v1/ingress/webcheck),
             in order, and appends what the gateway answered to the journal. Safe to stop and
             start again: progress is kept in the state file, and a call sent twice is replayed
             by the gateway, not issued twice. With --follow it keeps watching the folder.

options:
  --fn-map PROD=TEST    fiscal number in the spool -> TEST fiscal number of the gateway
                        (repeatable; a call for an unlisted number is never mirrored)
  --pay-map ID=TYPE     WebCheck payment form id -> CASH | CASHLESS_1 | CASHLESS_2 | CASHLESS_3
                        | FORM:n (the gateway's payment form number n, for a fifth form)
                        (repeatable; form 1 is CASH unless overridden)
  --gateway-map TEST=URL  run only: the gateway address of ONE of its registers, when it is
                        not the --gateway one (a gateway serves each register on its own port;
                        repeatable)
  --cashier-map A=B     cashier named in the spool -> cashier registered on the gateway
                        (repeatable; an unlisted cashier is sent as it is)
  --include-refused     REHEARSAL: also mirror the calls WebCheck answered false to (for a stand
                        where WebCheck itself cannot work); such calls are journalled as 'rehearsal'
  --drop-acquirer-slip  send card receipts without the terminal's requisites (for a gateway
                        too old to carry them: it refuses such a receipt whole)
  --summary             translate only: print only the counts - no receipt content, safe to share
  --heartbeat-dir DIR   run only: keep DIR\\webcheck-mirror.heartbeat.json up to date (alive,
                        counters, last errors) for the gateway's telemetry; nothing without it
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

/// Everything the command line can carry, for either command.
#[derive(Default)]
struct Options {
    config: Config,
    summary_only: bool,
    follow: bool,
    gateway: Option<String>,
    /// The gateway's register → its own address (`--gateway-map`).
    gateway_by_register: BTreeMap<String, String>,
    state: Option<PathBuf>,
    journal: Option<PathBuf>,
    /// `--heartbeat-dir`: the companions folder the heartbeat file is kept in.
    heartbeat_dir: Option<PathBuf>,
    paths: Vec<String>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        config: Config::new(),
        ..Options::default()
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--summary" => options.summary_only = true,
            "--follow" => options.follow = true,
            "--include-refused" => options.config.include_refused = true,
            "--drop-acquirer-slip" => options.config.drop_acquirer_slip = true,
            "--gateway" | "--state" | "--journal" | "--heartbeat-dir" => {
                let value = rest
                    .next()
                    .ok_or_else(|| format!("{arg} needs a value\n\n{USAGE}"))?;
                match arg.as_str() {
                    "--gateway" => options.gateway = Some(value.clone()),
                    "--state" => options.state = Some(PathBuf::from(value)),
                    "--heartbeat-dir" => options.heartbeat_dir = Some(PathBuf::from(value)),
                    _ => options.journal = Some(PathBuf::from(value)),
                }
            }
            "--fn-map" | "--pay-map" | "--cashier-map" | "--gateway-map" => {
                let value = rest
                    .next()
                    .ok_or_else(|| format!("{arg} needs a value\n\n{USAGE}"))?;
                let (left, right) = value
                    .split_once('=')
                    .ok_or_else(|| format!("{arg} {value}: expected LEFT=RIGHT"))?;
                match arg.as_str() {
                    "--fn-map" => {
                        options
                            .config
                            .fn_map
                            .insert(left.to_owned(), right.to_owned());
                    }
                    "--cashier-map" => {
                        options
                            .config
                            .cashier_map
                            .insert(left.to_owned(), right.to_owned());
                    }
                    "--gateway-map" => {
                        if left.is_empty()
                            || !(right.starts_with("http://") || right.starts_with("https://"))
                        {
                            return Err(format!(
                                "--gateway-map {value}: expected TESTFN=http://HOST:PORT"
                            ));
                        }
                        options
                            .gateway_by_register
                            .insert(left.to_owned(), right.to_owned());
                    }
                    _ => {
                        let id = left
                            .parse::<u32>()
                            .map_err(|_| format!("--pay-map {value}: the id must be a number"))?;
                        if !matches!(right, "CASH" | "CASHLESS_1" | "CASHLESS_2" | "CASHLESS_3")
                            && prro_webcheck_mirror::translate::form_target(right).is_none()
                        {
                            return Err(format!("--pay-map {value}: unknown payment type"));
                        }
                        options.config.pay_map.insert(id, right.to_owned());
                    }
                }
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown option {flag}\n\n{USAGE}"))
            }
            path => options.paths.push(path.to_owned()),
        }
    }
    Ok(options)
}

fn dispatch(args: &[String], out: &mut dyn Write) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("translate") => translate_command(&parse(&args[1..])?, out),
        Some("run") => run_command(&parse(&args[1..])?, out),
        _ => Err(USAGE.to_owned()),
    }
}

fn translate_command(options: &Options, out: &mut dyn Write) -> Result<(), String> {
    if options.paths.is_empty() {
        return Err(USAGE.to_owned());
    }
    let mut session = Session::default();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut unreadable: u64 = 0;
    for file in &options.paths {
        let reader = std::fs::File::open(file).map_err(|e| format!("{file}: {e}"))?;
        for (index, line) in std::io::BufReader::new(reader).lines().enumerate() {
            let line = line.map_err(|e| format!("{file}:{}: {e}", index + 1))?;
            if line.trim().is_empty() {
                continue;
            }
            let call = match spool::parse_line(&line) {
                Ok(call) => call,
                Err(spool::SpoolError::UnknownVersion(v)) => {
                    return Err(format!(
                        "{file}:{}: {}",
                        index + 1,
                        spool::SpoolError::UnknownVersion(v)
                    ));
                }
                Err(spool::SpoolError::Malformed(_)) => {
                    // A torn line (the PC lost power mid-write) must not hide the rest of the day.
                    unreadable += 1;
                    continue;
                }
            };
            let outcome = translate(&call, &options.config, &mut session);
            let bucket = match &outcome {
                Outcome::Ignored => "ignored".to_owned(),
                Outcome::NotMirrored { code, .. } => format!("not_mirrored:{code}"),
                // A call that came through the add-in is counted as the WebCheck call it stands
                // for, marked so the two ways in can be told apart.
                Outcome::Mirror { .. } => match add_in_equivalent(&call) {
                    Some(equivalent) => format!("mirror:{} (add-in)", equivalent.verb),
                    None => format!("mirror:{}", call.verb),
                },
            };
            *counts.entry(bucket).or_default() += 1;
            if !options.summary_only && outcome != Outcome::Ignored {
                writeln!(out, "{}", render(&call, &outcome)).map_err(|e| e.to_string())?;
            }
        }
    }
    let summary = json!({"summary": counts, "unreadable_lines": unreadable});
    writeln!(out, "{summary}").map_err(|e| e.to_string())
}

fn run_command(options: &Options, out: &mut dyn Write) -> Result<(), String> {
    let missing = |what: &str| format!("run needs {what}\n\n{USAGE}");
    let gateway = options
        .gateway
        .as_deref()
        .ok_or_else(|| missing("--gateway URL"))?;
    let state = options
        .state
        .as_deref()
        .ok_or_else(|| missing("--state FILE"))?;
    let journal = options
        .journal
        .as_deref()
        .ok_or_else(|| missing("--journal FILE"))?;
    let [folder] = options.paths.as_slice() else {
        return Err(missing("exactly one spool folder"));
    };
    if options.config.fn_map.is_empty() {
        // Not an error of form — but a run that can mirror nothing is a mistake worth a word.
        return Err(
            "run needs at least one --fn-map PROD=TEST: without it no call is ever sent".to_owned(),
        );
    }

    let mut gateway = options.gateway_by_register.iter().fold(
        HttpGateway::new(gateway, std::time::Duration::from_secs(120)),
        |gateway, (fiscal_number, base)| gateway.with_register(fiscal_number, base),
    );

    let Some(dir) = options.heartbeat_dir.as_deref() else {
        return run_loop(options, &mut gateway, folder, state, journal, None, out);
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
    let result = run_loop(
        options,
        &mut gateway,
        folder,
        state,
        journal,
        Some(&heartbeat),
        out,
    );
    drop(ticker);
    // A run that ends by itself — one pass done, or stopped by an error (already recorded
    // with its kind) — says so. A killed mirror just goes stale.
    heartbeat.stop();
    result
}

fn run_loop(
    options: &Options,
    gateway: &mut HttpGateway,
    folder: &str,
    state: &Path,
    journal: &Path,
    heartbeat: Option<&Heartbeat>,
    out: &mut dyn Write,
) -> Result<(), String> {
    loop {
        let files = spool_files(Path::new(folder)).map_err(|e| {
            if let Some(heartbeat) = heartbeat {
                heartbeat.error(heartbeat::kind::SPOOL_READ_FAILED, &e.to_string());
            }
            e.to_string()
        })?;
        let counts = Runner {
            gateway: &mut *gateway,
            config: &options.config,
            retry: Retry::default(),
            state_path: state,
            journal_path: journal,
            heartbeat,
        }
        .pass(&files)
        .map_err(|e| e.to_string())?;
        // While following, an idle pass prints nothing; a single pass always reports.
        if counts != Counts::default() || !options.follow {
            let line = json!({
                "pass": {
                    "match": counts.matched,
                    "diverged": counts.diverged,
                    "rehearsed": counts.rehearsed,
                    "not_mirrored": counts.not_mirrored,
                    "ignored": counts.ignored,
                    "unreadable_lines": counts.unreadable,
                }
            });
            writeln!(out, "{line}").map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
        if !options.follow {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn render(call: &spool::SpoolCall, outcome: &Outcome) -> Value {
    let mut line = json!({"ts": call.ts, "pid": call.pid, "n": call.n, "verb": call.verb});
    match outcome {
        Outcome::Ignored => line["outcome"] = json!("ignored"),
        Outcome::NotMirrored { code, detail } => {
            line["outcome"] = json!("not_mirrored");
            line["code"] = json!(code);
            line["detail"] = json!(detail);
        }
        Outcome::Mirror { steps, notes } => {
            line["outcome"] = json!("mirror");
            line["notes"] = json!(notes);
            line["steps"] = steps
                .iter()
                .map(|step| match step {
                    Step::Post(command) => json!({"post": command}),
                    Step::ServiceOutAllCash {
                        fiscal_number,
                        cashier_id,
                        idempotency_key,
                    } => json!({
                        "service_out_all_cash": {
                            "fiscal_number": fiscal_number,
                            "cashier_id": cashier_id,
                            "idempotency_key": idempotency_key,
                        }
                    }),
                })
                .collect();
        }
    }
    line
}
