//! `prro-webcheck-mirror translate …` — show what a recorded day would send to the gateway.
//! `prro-webcheck-mirror run …`       — send it, and journal what the gateway answered.
//! `prro-webcheck-mirror reconcile …` — a day's Z reports, WebCheck's beside the gateway's.
//! `prro-webcheck-mirror service …`   — `run --follow`, or `answer`, as a Windows service.
//! `prro-webcheck-mirror answer …`    — answer 1C's add-in calls from the gateway, WebCheck not called.
//! `prro-webcheck-mirror answer-pending …` — a person's look at the documents `answer` has no outcome for.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use prro_webcheck_mirror::answer_service;
use prro_webcheck_mirror::auto_reconcile::AutoReconcile;
use prro_webcheck_mirror::build_info;
use prro_webcheck_mirror::heartbeat::{self, Detail, Heartbeat, DEFAULT_DETAIL};
use prro_webcheck_mirror::printing;
use prro_webcheck_mirror::reconcile::{self, Day, HttpReader, Pair};
use prro_webcheck_mirror::run::{
    pass_line, spool_files, Counts, FollowOptions, HttpGateway, Retry, Runner, Settings,
};
use prro_webcheck_mirror::service::{self, Runs};
use prro_webcheck_mirror::spool;
use prro_webcheck_mirror::translate::{
    label, translate, Config, Outcome, ServerEntrance, Session, Step,
};
use serde_json::{json, Value};

const USAGE: &str = "\
usage: prro-webcheck-mirror translate [options] <spool file>...
       prro-webcheck-mirror run --gateway URL --state FILE --journal FILE [--follow] [options] <spool folder>
       prro-webcheck-mirror reconcile --gateway URL --journal FILE [--date YYYY-MM-DD | --last]
                            <webcheck register>=<gateway register> <spool folder>
       prro-webcheck-mirror service install --name NAME [--log-dir DIR] -- <the arguments of run>
       prro-webcheck-mirror service install --answer --name NAME [--log-dir DIR] -- <the arguments of answer>
       prro-webcheck-mirror service uninstall --name NAME [--wait-seconds N]
       prro-webcheck-mirror answer --gateway URL --state FILE --journal-dir DIR --fn-map FN=FN
                            [--listen 127.0.0.1:PORT] [--answer-budget-seconds N]
                            [--repeat-window-seconds N]
                            [--print-url URL --printer-map FN=NAME] [options]
       prro-webcheck-mirror answer-pending list | forget KEY | resend KEY [--listen 127.0.0.1:PORT]
       prro-webcheck-mirror --version

  translate  Reads the tee's spool files (calls-YYYYMMDD.jsonl), in the order given, and prints
             what each recorded call would send to the gateway. Sends nothing.
  run        Sends every recorded call not yet sent to the gateway (POST URL/v1/ingress/webcheck),
             in order, and appends what the gateway answered to the journal. Safe to stop and
             start again: progress is kept in the state file, and a call sent twice is replayed
             by the gateway, not issued twice. With --follow it keeps watching the folder.
  reconcile  For each shift the register closed that day (--last, the default: its last day in
             the recording): WebCheck's Z (from the recording) beside the gateway's (read-only,
             GET URL/v1/print/<register>?number=<the Z the journal names>), line by line, and
             EQUAL / DIFFERS (n lines). Numbers only - safe to share. Sends nothing.
  service    Windows only, from an administrator's prompt. install registers `run --follow`
             with the arguments after `--` as the Windows service NAME: no console window,
             starts with Windows, started again after a crash; start it with `sc start NAME`,
             stop it with `sc stop NAME`. Relative paths are made full at install. A gateway
             that cannot be reached (any pass that fails) is tried again every 20 s instead of
             ending it. What run prints goes to DIR\\webcheck-mirror-service-YYYY-MM-DD.log
             (default DIR: `logs` beside the journal; 30 days kept). uninstall stops it
             gracefully (waiting up to N s, default 90) and removes it; the state file, the
             journal and the logs stay.
             With --answer it is `answer` that runs, not `run`: --state, --journal-dir and
             --log-dir are by default state.json, journal and logs in %ProgramData%\\PRRO\\answer;
             a stop lets the calls in hand end first (uninstall: give it --wait-seconds 180);
             started again also after it stopped with an error. The logs are
             webcheck-answer-service-YYYY-MM-DD.log.
  answer     WebCheck is NOT there: the add-in class (windows/webcheck-tee, AddInMode = answer)
             asks this service, and 1C is answered from the gateway. Every accepted receipt is
             a fiscal document of the gateway's register. Listens on this PC's loopback only
             (default 127.0.0.1:18090). A document whose outcome is not known is kept in the
             state file - never delete it while the service has one (answer-pending list).
  answer-pending
             Asks the RUNNING answer service (at --listen, the same default). list: the documents
             without a known outcome and those 1C does not know of - no receipt contents. forget:
             drops one. resend: asks the gateway about it now, under its own key - IF IT HAD
             NEVER ARRIVED, IT IS ISSUED NOW. Each is written to the service's journal.

options:
  --fn-map PROD=TEST    fiscal number in the spool -> TEST fiscal number of the gateway
                        (repeatable; a call for an unlisted number is never mirrored)
  --pay-map ID=TYPE     WebCheck payment form id -> CASH | CASHLESS_1 | CASHLESS_2 | CASHLESS_3
                        | FORM:n (the gateway's payment form number n, for a fifth form)
                        (repeatable; form 1 is CASH unless overridden)
  --advance-form PROD=ID  WebCheck's payment form id of an advance payment on ONE of its registers,
                        when it is not 4 (its owner added payment forms before the advance form
                        appeared); only for WebCheck's server variant (repeatable)
  --gateway-map TEST=URL  run, reconcile: the gateway address of ONE of its registers, when it
                        is not the --gateway one (a gateway serves each register on its own
                        port; repeatable)
  --date YYYY-MM-DD     reconcile only: the shifts whose Z was made that day
  --last                reconcile only: the register's last day in the recording (the default)
  --cashier-map A=B     cashier named in the spool -> cashier registered on the gateway
                        (repeatable; an unlisted cashier is sent as it is)
  --include-refused     REHEARSAL: also mirror the calls WebCheck answered false to (for a stand
                        where WebCheck itself cannot work); such calls are journalled as 'rehearsal'
  --drop-acquirer-slip  send card receipts without the terminal's requisites (for a gateway
                        too old to carry them: it refuses such a receipt whole)
  --server-entrance send|show
                        run: the calls 1C makes through WebCheck's server variant (recorded as
                        Server.*). send (the default): sent like the others, when they read
                        completely as WebCheck's XML; show: only journalled, with the commands
                        that would go. Switch it with the shift closed: what was shown is not
                        sent later
  --summary             translate only: print only the counts - no receipt content, safe to share
  --heartbeat-dir DIR   run, answer: keep DIR\\webcheck-mirror.heartbeat.json (answer:
                        webcheck-answer.heartbeat.json) up to date (alive, counters, last errors)
                        for the gateway's telemetry; nothing without it
  --no-reconcile        run --follow and the service: do not compare each shift the mirror
                        closes (WebCheck's Z beside the gateway's, as reconcile does) by itself;
                        on by default, verdicts in reconcile.jsonl beside the journal
  --heartbeat-detail full|names|off
                        run: how much of a discrepancy the heartbeat (which leaves the PC)
                        carries. full (the default, for the test period): a differing shift's
                        lines with both sides' sums, the gateway's message on a diverged call;
                        names: line names and codes only, no sums, no message; off: shifts as
                        counters only, a diverged call's codes. Never people, tax numbers, goods
  --listen HOST:PORT    answer, answer-pending: the loopback address the service listens on
  --journal-dir DIR     answer only: every answered call, a file a day (calls-YYYYMMDD.jsonl, the
                        tee's format)
  --answer-budget-seconds N
                        answer only: how long one call may keep 1C waiting, all in all (default 120,
                        10..300). What is not decided by then is told as not known, or as not
                        issued when the gateway took nothing
  --repeat-window-seconds N
                        answer only: the same document asked again within N seconds after its outcome
                        became unknown is the cashier repeating it: one receipt. Later it is a new
                        sale (default 600, 1..3600)
  --print-url URL       answer only: hand issued receipts, Z and X reports and cash receipts to
                        the print service at URL (http://127.0.0.1:9120; this PC only). Without it
                        nothing is printed
  --printer-map FN=NAME answer only: 1C's register -> its printer's name at the print service
                        (repeatable; a register without one is not printed)
  --print-url-by-session PORT
                        answer only: a terminal server where every Windows session runs its own
                        print service: session N's listens on 127.0.0.1:PORT+N. A call without a
                        known session goes to --print-url
  --print-timeout-ms N  answer only: how long the print service may take (default 3000, at most
                        10000). What becomes of the paper never changes the answer to 1C
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Not locked: `answer` prints from another thread, which would wait for ever for a lock held
    // here.
    match dispatch(&args, &mut std::io::stdout()) {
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
    /// `reconcile --date`.
    date: Option<String>,
    /// `reconcile --last`.
    last: bool,
    /// `run --follow --no-reconcile`: no comparison of closed shifts by the mirror itself.
    no_reconcile: bool,
    /// `--heartbeat-detail`.
    detail: Option<Detail>,
    /// `answer --listen`.
    listen: Option<String>,
    /// `answer --journal-dir`.
    journal_dir: Option<PathBuf>,
    /// `answer --answer-budget-seconds`.
    answer_budget: Option<u64>,
    /// `answer --repeat-window-seconds`.
    repeat_window: Option<u64>,
    /// `answer`'s `--print-…` and `--printer-map`.
    printing: printing::Settings,
    paths: Vec<String>,
}

impl Options {
    fn follow_options(&self) -> FollowOptions {
        FollowOptions {
            reconcile_shifts: !self.no_reconcile,
            detail: self.detail.unwrap_or(DEFAULT_DETAIL),
        }
    }
}

fn seconds(
    option: &str,
    value: &str,
    within: &std::ops::RangeInclusive<u64>,
) -> Result<u64, String> {
    let seconds = value.parse::<u64>().ok().filter(|s| within.contains(s));
    seconds.ok_or_else(|| {
        let (least, most) = (within.start(), within.end());
        format!("{option} {value}: expected {least}..{most} seconds")
    })
}

/// An option that takes a value must also be named in `absolute_run_arguments`.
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
            "--last" => options.last = true,
            "--no-reconcile" => options.no_reconcile = true,
            "--gateway"
            | "--state"
            | "--journal"
            | "--heartbeat-dir"
            | "--date"
            | "--heartbeat-detail"
            | "--server-entrance"
            | "--listen"
            | "--journal-dir"
            | "--answer-budget-seconds"
            | "--repeat-window-seconds"
            | "--print-url"
            | "--print-url-by-session"
            | "--print-timeout-ms" => {
                let value = rest
                    .next()
                    .ok_or_else(|| format!("{arg} needs a value\n\n{USAGE}"))?;
                match arg.as_str() {
                    "--listen" => options.listen = Some(value.clone()),
                    "--journal-dir" => options.journal_dir = Some(PathBuf::from(value)),
                    "--answer-budget-seconds" => {
                        let within =
                            answer_service::MIN_BUDGET_SECS..=answer_service::MAX_BUDGET_SECS;
                        options.answer_budget = Some(seconds(arg, value, &within)?);
                    }
                    "--repeat-window-seconds" => {
                        let within = 1..=answer_service::MAX_REPEAT_WINDOW_SECS;
                        options.repeat_window = Some(seconds(arg, value, &within)?);
                    }
                    "--print-url" => options.printing.url = Some(printing::loopback_url(value)?),
                    "--print-url-by-session" => {
                        let port = value.parse::<u16>().ok().filter(|port| *port > 0);
                        options.printing.session_base_port = Some(port.ok_or_else(|| {
                            format!("--print-url-by-session {value}: expected a port number")
                        })?);
                    }
                    "--print-timeout-ms" => {
                        let within = 1..=printing::MAX_TIMEOUT_MS;
                        let millis = value.parse::<u64>().ok().filter(|ms| within.contains(ms));
                        options.printing.timeout =
                            Duration::from_millis(millis.ok_or_else(|| {
                                format!(
                                    "--print-timeout-ms {value}: expected 1..{} milliseconds",
                                    printing::MAX_TIMEOUT_MS
                                )
                            })?);
                    }
                    "--gateway" => options.gateway = Some(value.clone()),
                    "--state" => options.state = Some(PathBuf::from(value)),
                    "--heartbeat-dir" => options.heartbeat_dir = Some(PathBuf::from(value)),
                    "--date" => options.date = Some(value.clone()),
                    "--heartbeat-detail" => {
                        options.detail = Some(Detail::parse(value).ok_or_else(|| {
                            format!("--heartbeat-detail {value}: expected full | names | off")
                        })?);
                    }
                    "--server-entrance" => {
                        options.config.server_entrance =
                            ServerEntrance::parse(value).ok_or_else(|| {
                                format!("--server-entrance {value}: expected send | show")
                            })?;
                    }
                    _ => options.journal = Some(PathBuf::from(value)),
                }
            }
            "--fn-map" | "--pay-map" | "--cashier-map" | "--gateway-map" | "--advance-form"
            | "--printer-map" => {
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
                    "--printer-map" => {
                        if left.is_empty() || right.is_empty() {
                            return Err(format!("--printer-map {value}: expected FN=PRINTER"));
                        }
                        options
                            .printing
                            .printer_by_register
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
                    "--advance-form" => {
                        // Form 1 is cash: an advance payment is never made with it.
                        let id = right.parse::<u32>().ok().filter(|id| *id >= 2);
                        let (false, Some(id)) = (left.is_empty(), id) else {
                            return Err(format!(
                                "--advance-form {value}: expected PRODFN=ID, the id a number from 2"
                            ));
                        };
                        options.config.advance_forms.insert(left.to_owned(), id);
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
        Some("reconcile") => reconcile_command(&parse(&args[1..])?, out),
        Some("service") => service_command(&args[1..], out),
        Some("answer") => answer_command(&parse(&args[1..])?),
        Some("answer-pending") => answer_pending_command(&parse(&args[1..])?, out),
        Some("--version" | "-V") if args.len() == 1 => writeln!(
            out,
            "prro-webcheck-mirror {} {}",
            build_info::VERSION,
            build_info::TARGET
        )
        .map_err(|e| e.to_string()),
        _ => Err(USAGE.to_owned()),
    }
}

/// `answer`'s settings, checked: what `answer` refuses to start without. `service install
/// --answer` checks the same before it registers anything.
fn answer_settings(options: &Options) -> Result<answer_service::Settings, String> {
    let missing = |what: &str| format!("answer needs {what}\n\n{USAGE}");
    let listen = options
        .listen
        .as_deref()
        .unwrap_or(answer_service::DEFAULT_LISTEN);
    let listen = answer_service::loopback(listen)?;
    let gateway = options
        .gateway
        .clone()
        .ok_or_else(|| missing("--gateway URL"))?;
    let state = options
        .state
        .clone()
        .ok_or_else(|| missing("--state FILE"))?;
    let journal_dir = options
        .journal_dir
        .clone()
        .ok_or_else(|| missing("--journal-dir DIR"))?;
    if options.config.fn_map.is_empty() {
        return Err(missing(
            "at least one --fn-map FN=FN (1C's register = the gateway's)",
        ));
    }
    if !options.paths.is_empty() {
        return Err(missing("no spool: it answers 1C itself"));
    }
    let printers = &options.printing.printer_by_register;
    if let Some(unknown) = printers
        .keys()
        .find(|register| !options.config.fn_map.contains_key(*register))
    {
        return Err(format!(
            "--printer-map {unknown}: no --fn-map names this register (it is 1C's number, the left one)"
        ));
    }
    let budget = options
        .answer_budget
        .unwrap_or(answer_service::DEFAULT_BUDGET_SECS);
    let repeat_window = options
        .repeat_window
        .unwrap_or(answer_service::DEFAULT_REPEAT_WINDOW_SECS);
    Ok(answer_service::Settings {
        listen,
        gateway,
        gateway_by_register: options.gateway_by_register.clone(),
        config: options.config.clone(),
        state,
        journal_dir,
        timing: answer_service::Timing::of(Duration::from_secs(budget)),
        repeat_window: Duration::from_secs(repeat_window),
        printing: options.printing.clone(),
        heartbeat_dir: options.heartbeat_dir.clone(),
    })
}

/// In a console nobody asks for a stop: the program is ended.
fn answer_command(options: &Options) -> Result<(), String> {
    let say: answer_service::Say = Arc::new(answer_service::say_on_the_console);
    let never = service::StopSignal::new();
    answer_service::answer_until(&answer_settings(options)?, &never, &say)
}

/// Always through the running service: the state file has one writer, and `resend` needs the
/// service's gateway addresses.
fn answer_pending_command(options: &Options, out: &mut dyn Write) -> Result<(), String> {
    let listen = options
        .listen
        .as_deref()
        .unwrap_or(answer_service::DEFAULT_LISTEN);
    let address = answer_service::loopback(listen)?;
    let paths: Vec<&str> = options.paths.iter().map(String::as_str).collect();
    let (action, key) = match paths[..] {
        ["list"] => ("list", ""),
        [action @ ("forget" | "resend"), key] => (action, key),
        _ => {
            return Err(format!(
                "answer-pending needs list, forget KEY or resend KEY\n\n{USAGE}"
            ))
        }
    };
    let order = json!({"v": 1, "action": action, "key": key});
    // `resend` takes as long as a call may, and the wait for the register before it.
    let within = Duration::from_secs(answer_service::MAX_BUDGET_SECS + 30);
    let answered = ureq::post(&format!("http://{address}/v1/addin/pending"))
        .timeout(within)
        .set("Content-Type", "application/json")
        .send_string(&order.to_string());
    let answer = match answered {
        Ok(response) => response.into_string().map_err(|e| e.to_string())?,
        Err(ureq::Error::Status(_, response)) => {
            let body = response.into_string().unwrap_or_default();
            let body: Value = serde_json::from_str(&body).unwrap_or_default();
            let why = body["error"].as_str().unwrap_or("refused");
            return Err(format!("answer-pending {action}: {why}"));
        }
        Err(ureq::Error::Transport(e)) => {
            return Err(format!(
                "http://{address}: the answer service does not answer ({}). Start it first: \
                 starting it sends nothing to the gateway",
                e.kind()
            ))
        }
    };
    let answer: Value =
        serde_json::from_str(&answer).map_err(|_| format!("http://{address}: not our service"))?;
    let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
    let mut lines = Vec::new();
    if action == "list" {
        for (list, what) in [("pending", "PENDING"), ("orphans", "ORPHAN")] {
            for entry in answer[list].as_array().into_iter().flatten() {
                let state = match (entry["outcome"].as_str(), entry["held"].as_bool()) {
                    (Some("issued"), _) => format!("issued {}", text(&entry["fiscal_id"])),
                    (_, Some(true)) => "unknown, held by the gateway".to_owned(),
                    (_, Some(false)) => "unknown, may never have arrived".to_owned(),
                    _ => "unknown".to_owned(),
                };
                let age = entry["age_seconds"]
                    .as_u64()
                    .map_or_else(|| "?".to_owned(), |s| format!("{} min", s / 60));
                lines.push(format!(
                    "{what} {} register {} {} age {age}: {state}",
                    text(&entry["key"]),
                    text(&entry["register"]),
                    text(&entry["kind"]),
                ));
            }
        }
        if lines.is_empty() {
            lines.push("NOTHING PENDING, no orphans".to_owned());
        }
    } else {
        let outcome = text(&answer["outcome"]).to_uppercase();
        let details = [text(&answer["fiscal_id"]), text(&answer["text"])];
        let details: Vec<&str> = details
            .iter()
            .map(String::as_str)
            .filter(|detail| !detail.is_empty())
            .collect();
        lines.push(format!("{outcome} {key} {}", details.join(" ")));
        if outcome == "ISSUED" {
            lines.push("1C has not been told of it.".to_owned());
        }
    }
    for line in lines {
        writeln!(out, "{}", line.trim_end()).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

fn reconcile_command(options: &Options, out: &mut dyn Write) -> Result<(), String> {
    let missing = |what: &str| format!("reconcile needs {what}\n\n{USAGE}");
    let gateway = options
        .gateway
        .as_deref()
        .ok_or_else(|| missing("--gateway URL"))?;
    let journal = options
        .journal
        .as_deref()
        .ok_or_else(|| missing("--journal FILE"))?;
    let [pair, folder] = options.paths.as_slice() else {
        return Err(missing(
            "<webcheck register>=<gateway register> and the spool folder",
        ));
    };
    let pair = match pair.split_once('=') {
        Some((webcheck, ours)) if !webcheck.trim().is_empty() && !ours.trim().is_empty() => Pair {
            webcheck: webcheck.trim().to_owned(),
            gateway: ours.trim().to_owned(),
        },
        _ => {
            return Err(format!(
                "{pair}: expected <webcheck register>=<gateway register>"
            ))
        }
    };
    let day = match (&options.date, options.last) {
        (Some(_), true) => return Err("reconcile: --date or --last, not both".to_owned()),
        (Some(date), false) if reconcile::is_date(date) => Day::Date(date.clone()),
        (Some(date), false) => return Err(format!("--date {date}: expected YYYY-MM-DD")),
        (None, _) => Day::Last,
    };
    let files = spool_files(Path::new(folder)).map_err(|e| e.to_string())?;
    // No journal yet: the mirror has sent nothing, which the report says shift by shift.
    let journal_text = match std::fs::read_to_string(journal) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", journal.display())),
    };
    let mut reader = options.gateway_by_register.iter().fold(
        HttpReader::new(gateway, std::time::Duration::from_secs(30)),
        |reader, (fiscal_number, base)| reader.with_register(fiscal_number, base),
    );
    let report = reconcile::reconcile(&files, &journal_text, &pair, &day, &mut reader)?;
    out.write_all(report.as_bytes())
        .map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())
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
                // A call that came through the add-in or the server variant is counted as the
                // WebCheck call it stands for, marked so the ways in can be told apart.
                Outcome::Mirror { .. } => format!("mirror:{}", label(&call)),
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

/// `run`'s settings, checked: what `run` refuses to start without. `service install` checks the
/// same before it registers anything, and `service run` before it follows.
fn run_settings(options: &Options) -> Result<Settings, String> {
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
    Ok(Settings {
        gateway: gateway.to_owned(),
        gateway_by_register: options.gateway_by_register.clone(),
        config: options.config.clone(),
        folder: PathBuf::from(folder),
        state: state.to_path_buf(),
        journal: journal.to_path_buf(),
        heartbeat_dir: options.heartbeat_dir.clone(),
    })
}

fn run_command(options: &Options, out: &mut dyn Write) -> Result<(), String> {
    let settings = run_settings(options)?;
    let mut gateway = options.gateway_by_register.iter().fold(
        HttpGateway::new(&settings.gateway, std::time::Duration::from_secs(120)),
        |gateway, (fiscal_number, base)| gateway.with_register(fiscal_number, base),
    );
    // Only while following: a single pass stays exactly what it was.
    let follow_options = options.follow_options();
    let reconciles = options.follow && follow_options.reconcile_shifts;

    let Some(dir) = options.heartbeat_dir.as_deref() else {
        let mut reconcile = reconciles.then(|| AutoReconcile::for_settings(&settings, None));
        return run_loop(
            options,
            &settings,
            &mut gateway,
            None,
            reconcile.as_mut(),
            out,
        );
    };
    let heartbeat = Heartbeat::with_detail(dir, follow_options.detail)
        .map_err(|e| format!("--heartbeat-dir {}: {e}", dir.display()))?;
    // The counters since installation, in the state folder. A first start says nothing on the
    // console; a counters file that cannot be read says so (the counters start from zero).
    let counters = heartbeat::counters_path(&settings.state);
    let from = heartbeat.keep_counters_in(&counters);
    if let heartbeat::CountersFrom::Unreadable(_) = from {
        eprintln!("{}", from.words(&counters));
    }
    let mut reconcile =
        reconciles.then(|| AutoReconcile::for_settings(&settings, Some(&heartbeat)));
    heartbeat.install_panic_hook();
    // The first beat at once; a write that fails is counted and tried again — a heartbeat
    // never stops the mirror.
    let _ = heartbeat.write();
    let ticker = heartbeat
        .tick_every(heartbeat::EVERY)
        .map_err(|e| format!("the heartbeat thread could not start: {e}"))?;
    let result = run_loop(
        options,
        &settings,
        &mut gateway,
        Some(&heartbeat),
        reconcile.as_mut(),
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
    settings: &Settings,
    gateway: &mut HttpGateway,
    heartbeat: Option<&Heartbeat>,
    mut reconcile: Option<&mut AutoReconcile>,
    out: &mut dyn Write,
) -> Result<(), String> {
    loop {
        let files = spool_files(&settings.folder).map_err(|e| {
            if let Some(heartbeat) = heartbeat {
                heartbeat.error(heartbeat::kind::SPOOL_READ_FAILED, &e.to_string());
            }
            e.to_string()
        })?;
        let counts = Runner {
            gateway: &mut *gateway,
            config: &options.config,
            retry: Retry::default(),
            state_path: &settings.state,
            journal_path: &settings.journal,
            heartbeat,
        }
        .pass(&files)
        .map_err(|e| e.to_string())?;
        // While following, an idle pass prints nothing; a single pass always reports.
        if counts != Counts::default() || !options.follow {
            let line = pass_line(&counts);
            writeln!(out, "{line}").map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
        if !options.follow {
            return Ok(());
        }
        if let Some(reconcile) = reconcile.as_deref_mut() {
            for line in reconcile.step() {
                // A line that cannot be printed is lost: reconciling never stops the mirror.
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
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

// ── service ──────────────────────────────────────────────────────────────────────────────────

/// `service install | uninstall | run` — `run --follow`, or `answer` (`--answer`), as a Windows
/// service (src/service.rs).
fn service_command(args: &[String], out: &mut dyn Write) -> Result<(), String> {
    let command = service::parse(args).map_err(|e| format!("{e}\n\n{USAGE}"))?;
    match command {
        service::Command::Install {
            runs,
            name,
            log_dir,
            run_args,
        } => {
            let to_install = match runs {
                Runs::Follow => mirror_to_install(&run_args)?,
                Runs::Answer => {
                    let data = std::env::var_os("ProgramData").map(PathBuf::from);
                    answer_to_install(&run_args, data.as_deref())?
                }
            };
            let log_dir = match log_dir {
                Some(dir) => std::path::absolute(&dir)
                    .map_err(|e| format!("--log-dir {}: {e}", dir.display()))?,
                None => to_install.default_log_dir,
            };
            let registration = service::Registration {
                display_name: runs.display_name(&name),
                description: format!("{} Log: {}", to_install.description, log_dir.display()),
                shutdown_within: to_install.shutdown_within,
                again_after_an_error: runs == Runs::Answer,
            };
            service_install(
                runs,
                &name,
                service::launch_arguments(runs, &name, &log_dir, &to_install.arguments),
                &registration,
            )?;
            if let Some(folder) = &to_install.folder {
                std::fs::create_dir_all(folder).map_err(|e| {
                    format!(
                        "service {name} is installed, but {}: {e} - make the folder before starting it",
                        folder.display()
                    )
                })?;
            }
            writeln!(
                out,
                "SERVICE_INSTALLED OK name={name} log={}\n{}\
                 It starts with Windows. Start it now: sc start {name}",
                log_dir.display(),
                to_install.note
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
        // Checked here, refused inside the service, where its log can say why: a service has no
        // console. (`service install` checked the same arguments.)
        service::Command::Run {
            runs: Runs::Follow,
            name,
            log_dir,
            run_args,
        } => {
            let options = parse(&run_args);
            let follow_options = options
                .as_ref()
                .map_or_else(|_| FollowOptions::default(), Options::follow_options);
            let settings = options.and_then(|options| run_settings(&options));
            let beside = settings.as_ref().ok().map(|s| s.journal.clone());
            let log_dir = log_dir.or(beside.map(|journal| service::default_log_dir(&journal)));
            let service_name = name.clone();
            service_run(Runs::Follow, &name, None, log_dir, move |stop, log| {
                service::serve_with(
                    &service_name,
                    settings,
                    follow_options,
                    &service::Timing::default(),
                    stop,
                    log.as_ref(),
                )
            })
        }
        service::Command::Run {
            runs: Runs::Answer,
            name,
            log_dir,
            run_args,
        } => {
            let settings = parse(&run_args).and_then(|options| answer_settings(&options));
            let kept = settings.as_ref().ok();
            let log_dir = log_dir.or(kept.map(|s| service::default_log_dir(&s.state)));
            let stops_within = kept.map(|s| answer_service::stops_within(s.timing.budget));
            let service_name = name.clone();
            service_run(
                Runs::Answer,
                &name,
                stops_within,
                log_dir,
                move |stop, log| {
                    answer_service::serve_as_service(&service_name, settings, stop, log)
                },
            )
        }
    }
}

/// What `service install` is about to register.
struct ToInstall {
    /// Its command's arguments, every path in them full: the service starts in the Windows system
    /// folder, so none may depend on the folder this command was typed in.
    arguments: Vec<String>,
    description: String,
    default_log_dir: PathBuf,
    shutdown_within: Option<Duration>,
    /// A folder to make, that must be there when it starts.
    folder: Option<PathBuf>,
    /// Lines for whoever installs it.
    note: String,
}

/// Refused before anything is registered, exactly as `run` refuses them.
fn mirror_to_install(run_args: &[String]) -> Result<ToInstall, String> {
    run_settings(&parse(run_args)?)?;
    let arguments = absolute_run_arguments(run_args)?;
    let settings = run_settings(&parse(&arguments)?)?;
    Ok(ToInstall {
        arguments,
        description: format!(
            "Sends the calls the tee recorded in {} to the PRRO gateway at {} (a test fiscal \
             number); journal {}.",
            settings.folder.display(),
            settings.gateway,
            settings.journal.display(),
        ),
        default_log_dir: service::default_log_dir(&settings.journal),
        shutdown_within: None,
        folder: None,
        note: String::new(),
    })
}

/// The same for `answer`. What `--state` and `--journal-dir` do not say is under
/// `<program_data>\PRRO\answer`, and written into the service's own command line.
fn answer_to_install(args: &[String], program_data: Option<&Path>) -> Result<ToInstall, String> {
    let given = parse(args)?;
    let mut arguments = args.to_vec();
    if let Some(data) = program_data {
        let folder = data.join("PRRO").join("answer");
        for (option, there, name) in [
            ("--state", given.state.is_some(), "state.json"),
            ("--journal-dir", given.journal_dir.is_some(), "journal"),
        ] {
            if !there {
                let path = folder.join(name);
                let path = path
                    .to_str()
                    .ok_or_else(|| format!("{option} {}: not valid Unicode", path.display()))?;
                arguments.extend([option.to_owned(), path.to_owned()]);
            }
        }
    }
    answer_settings(&parse(&arguments)?)?;
    let arguments = absolute_run_arguments(&arguments)?;
    let settings = answer_settings(&parse(&arguments)?)?;
    Ok(ToInstall {
        arguments,
        description: format!(
            "Answers the cash program in WebCheck's place on http://{} from the PRRO gateway at {}: \
             every receipt is a real one of the gateway's register. State {}, journal {}.",
            settings.listen,
            settings.gateway,
            settings.state.display(),
            settings.journal_dir.display(),
        ),
        default_log_dir: service::default_log_dir(&settings.state),
        shutdown_within: Some(answer_service::stops_within(settings.timing.budget)),
        folder: settings.state.parent().map(Path::to_path_buf),
        note: format!(
            "It answers on http://{}\nstate   {}\njournal {}\n\
             Both hold whole receipts and have the rights of their folder: README, \"The state file\".\n",
            settings.listen,
            settings.state.display(),
            settings.journal_dir.display()
        ),
    })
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
            "--state" | "--journal" | "--heartbeat-dir" | "--journal-dir" => {
                made.push(arg.clone());
                if let Some(path) = rest.next() {
                    made.push(absolute(path)?);
                }
            }
            // `parse`'s other options that take a value: the value as it is.
            "--gateway"
            | "--date"
            | "--fn-map"
            | "--pay-map"
            | "--cashier-map"
            | "--gateway-map"
            | "--heartbeat-detail"
            | "--server-entrance"
            | "--advance-form"
            | "--listen"
            | "--answer-budget-seconds"
            | "--repeat-window-seconds"
            | "--print-url"
            | "--print-url-by-session"
            | "--print-timeout-ms"
            | "--printer-map" => {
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
fn service_install(
    _: Runs,
    name: &str,
    arguments: Vec<OsString>,
    registration: &service::Registration,
) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("where is this program? {e}"))?;
    prro_webcheck_mirror::service_windows::install(name, &exe, arguments, registration)
}

#[cfg(windows)]
fn service_uninstall(name: &str, wait: Duration) -> Result<(), String> {
    prro_webcheck_mirror::service_windows::uninstall(name, wait)
}

/// Run `body` as the service, its lines in the day's log. `stops_within`: how long a stop may
/// take, when it is not the mirror's.
#[cfg(windows)]
fn service_run(
    runs: Runs,
    name: &str,
    stops_within: Option<Duration>,
    log_dir: Option<PathBuf>,
    body: impl FnOnce(&service::StopSignal, &answer_service::Say) -> u32 + Send + 'static,
) -> Result<(), String> {
    use prro_webcheck_mirror::service_windows::{run, STOP_WAIT_HINT};
    run(name, stops_within.unwrap_or(STOP_WAIT_HINT), move |stop| {
        let log = log_dir
            .map(|dir| service::DailyLog::new(dir, runs.log_prefix(), service::LOG_KEEP_DAYS));
        let write: answer_service::Say = Arc::new(move |line: &str| {
            if let Some(log) = &log {
                log.line(line);
            }
        });
        body(&stop, &write)
    })
}

/// What every `service` command answers where there is no Windows service manager.
#[cfg(not(windows))]
fn not_windows(runs: Runs) -> String {
    format!(
        "Windows services exist only on Windows; use `prro-webcheck-mirror {}` here",
        runs.in_a_console()
    )
}

#[cfg(not(windows))]
fn service_install(
    runs: Runs,
    _: &str,
    _: Vec<OsString>,
    _: &service::Registration,
) -> Result<(), String> {
    Err(not_windows(runs))
}

#[cfg(not(windows))]
fn service_uninstall(_: &str, _: Duration) -> Result<(), String> {
    Err(not_windows(Runs::Follow))
}

#[cfg(not(windows))]
fn service_run(
    runs: Runs,
    _: &str,
    _: Option<Duration>,
    _: Option<PathBuf>,
    _: impl FnOnce(&service::StopSignal, &answer_service::Say) -> u32 + Send + 'static,
) -> Result<(), String> {
    Err(not_windows(runs))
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
            "--gateway",
            "http://127.0.0.1:18080",
            "--state",
            "mirror state.json",
            "--journal",
            &already_full,
            "--heartbeat-dir",
            "companions",
            "--fn-map",
            "4000000001=4000162280",
            "--pay-map",
            "5=FORM:5",
            "--advance-form",
            "4000000001=5",
            "--cashier-map",
            "3123456789=3987654321",
            "--gateway-map",
            "4000162281=http://127.0.0.1:18081",
            "--date",
            "2026-12-17",
            "--server-entrance",
            "show",
            "--include-refused",
            "--drop-acquirer-slip",
            "--summary",
            "--last",
            "spool folder",
        ]);
        let made = absolute_run_arguments(&given).unwrap();

        let expected: Vec<String> = given
            .iter()
            .map(|arg| match arg.as_str() {
                "mirror state.json" | "companions" | "spool folder" => full(arg),
                _ => arg.clone(),
            })
            .collect();
        assert_eq!(made, expected);
        // `run` reads them as it reads the given ones, only with full paths.
        let settings = run_settings(&parse(&made).unwrap()).unwrap();
        assert_eq!(settings.state, here.join("mirror state.json"));
        assert_eq!(settings.journal, here.join("already full.json"));
        assert_eq!(settings.heartbeat_dir, Some(here.join("companions")));
        assert_eq!(settings.folder, here.join("spool folder"));
        assert_eq!(settings.gateway, "http://127.0.0.1:18080");
        assert_eq!(
            settings.gateway_by_register["4000162281"],
            "http://127.0.0.1:18081"
        );
        assert_eq!(settings.config.fn_map["4000000001"], "4000162280");
        assert_eq!(settings.config.cashier_map["3123456789"], "3987654321");
        assert_eq!(settings.config.pay_map[&5], "FORM:5");
        assert_eq!(settings.config.advance_forms["4000000001"], 5);
        assert!(settings.config.include_refused && settings.config.drop_acquirer_slip);
        assert_eq!(settings.config.server_entrance, ServerEntrance::Show);
    }

    #[test]
    fn an_answering_service_is_installed_with_its_folder_named_and_what_answer_refuses_is_refused()
    {
        let data = std::env::current_dir().unwrap().join("Program Data");
        let folder = data.join("PRRO").join("answer");
        let given = strings(&[
            "--gateway",
            "http://127.0.0.1:8080",
            "--fn-map",
            "4000000001=4000000001",
            "--answer-budget-seconds",
            "60",
        ]);
        let made = answer_to_install(&given, Some(&data)).unwrap();
        let mut expected = given.clone();
        expected.extend(strings(&[
            "--state",
            folder.join("state.json").to_str().unwrap(),
            "--journal-dir",
            folder.join("journal").to_str().unwrap(),
        ]));
        assert_eq!(made.arguments, expected);
        assert_eq!(made.default_log_dir, folder.join("logs"));
        assert_eq!(made.folder, Some(folder));
        // The machine going down waits for the longest call, and a little more.
        assert_eq!(made.shutdown_within, Some(Duration::from_secs(90)));

        // Named ones stay, made full.
        let mut named = given.clone();
        named.extend(strings(&["--state", "mine.json", "--journal-dir", "calls"]));
        let made = answer_to_install(&named, Some(&data)).unwrap();
        let settings = answer_settings(&parse(&made.arguments).unwrap()).unwrap();
        let here = std::env::current_dir().unwrap();
        assert_eq!(settings.state, here.join("mine.json"));
        assert_eq!(settings.journal_dir, here.join("calls"));
        assert_eq!(made.folder, Some(here));

        // Without %ProgramData% nothing is guessed.
        let refused = answer_to_install(&given, None).err().unwrap();
        assert!(
            refused.starts_with("answer needs --state FILE"),
            "{refused}"
        );
        for (extra, why) in [
            (
                ["--listen", "0.0.0.0:18090"],
                "--listen 0.0.0.0:18090: only this PC's loopback",
            ),
            (["--print-url", "http://10.0.0.1:9120"], "--print-url"),
            (
                ["--printer-map", "4000000009=front"],
                "--printer-map 4000000009: no --fn-map",
            ),
            (["--state", "x"], ""),
            (["spool", "folder"], "answer needs no spool"),
        ] {
            let mut args = given.clone();
            args.extend(strings(&extra));
            match answer_to_install(&args, Some(&data)) {
                Ok(_) => assert_eq!(why, "", "{extra:?}"),
                Err(e) => assert!(!why.is_empty() && e.starts_with(why), "{extra:?}: {e}"),
            }
        }
    }
}
