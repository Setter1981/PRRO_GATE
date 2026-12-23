//! The mirror as a Windows service: `run --follow` without a console window that somebody could
//! close, started with Windows, stopped gracefully by the service manager.
//!
//! * `prro-webcheck-mirror service install --name NAME [--log-dir DIR] -- <run's arguments>`
//!   registers the service (automatic start, started again after a crash);
//! * the service manager then starts `prro-webcheck-mirror service run --name NAME --log-dir DIR
//!   -- <run's arguments>`, which follows the spool folder as `run --follow` does, with two
//!   differences: a pass that fails (the gateway not reached, a file that cannot be read or
//!   written) is tried again after [`RETRY_AFTER`] instead of ending the program, and what `run`
//!   prints goes to `DIR\webcheck-mirror-service-YYYY-MM-DD.log` (a service has no console);
//! * `prro-webcheck-mirror service uninstall --name NAME` stops it gracefully and takes it off
//!   the list of services; the state file, the journal and the logs are not touched.
//!
//! With `--answer` before `--` the service is `answer` instead ([`Runs`]): the same install,
//! uninstall, log and stop; what it does while it runs is `answer_service::serve_as_service`.
//!
//! What is here does not depend on Windows (the service's command line, its log, the loop it
//! runs, the stop signal); what talks to the service manager is `service_windows`, compiled on
//! Windows only — the same split as the gateway's (`rust/prro/src/runtime/service/`).

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crate::auto_reconcile::{self, AutoReconcile};
use crate::heartbeat::{self, kind, rfc3339_utc, Heartbeat};
use crate::run::{
    self, pass_line, spool_files, Counts, FollowOptions, Gateway, HttpGateway, Retry, Runner,
    Settings,
};
use crate::translate::Config;

/// The mirror's log files are `<LOG_PREFIX>-YYYY-MM-DD.log`.
pub const LOG_PREFIX: &str = "webcheck-mirror-service";
/// How many days of log files are kept.
pub const LOG_KEEP_DAYS: usize = 30;
/// How long the service waits after a pass that failed before it tries again: the gateway may
/// be restarting or being updated.
pub const RETRY_AFTER: Duration = Duration::from_secs(20);
/// How long `service uninstall` waits for the graceful stop when not told.
pub const DEFAULT_WAIT_SECONDS: u64 = 90;
/// The longest service name accepted.
pub const NAME_MAX_CHARS: usize = 80;
/// The exit code of a service that stopped by itself because its settings are refused (the
/// code `run` exits with in a console).
pub const EXIT_REFUSED: u32 = 2;

/// The exit code of a service that could not begin: its address is taken, its state file cannot
/// be read, its heartbeat folder cannot be made.
pub const EXIT_NOT_STARTED: u32 = 1;

/// Which of the program's commands a service runs. An installed service's command line without
/// `--answer` is the mirror's, as it was before there was a choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runs {
    /// `run --follow`.
    Follow,
    /// `answer`.
    Answer,
}

impl Runs {
    /// The command as it is typed in a console.
    pub fn in_a_console(self) -> &'static str {
        match self {
            Self::Follow => "run --follow",
            Self::Answer => "answer",
        }
    }

    /// The name of its log files.
    pub fn log_prefix(self) -> &'static str {
        match self {
            Self::Follow => LOG_PREFIX,
            Self::Answer => "webcheck-answer-service",
        }
    }

    /// The name in the Services list.
    pub fn display_name(self, name: &str) -> String {
        match self {
            Self::Follow => format!("PRRO WebCheck mirror ({name})"),
            Self::Answer => format!("PRRO WebCheck answer ({name})"),
        }
    }
}

/// What the service manager is told of a service beside its command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub display_name: String,
    pub description: String,
    /// How long a stop may take when the machine goes down; `None`: Windows' own limit.
    pub shutdown_within: Option<Duration>,
    /// Start it again also after it stopped by itself with an error, not only after a crash.
    pub again_after_an_error: bool,
}

/// A `service` command, read from the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `service install [--answer] --name NAME [--log-dir DIR] -- <its command's arguments>`.
    Install {
        runs: Runs,
        name: String,
        log_dir: Option<PathBuf>,
        run_args: Vec<String>,
    },
    /// `service uninstall --name NAME [--wait-seconds N]`.
    Uninstall { name: String, wait: Duration },
    /// `service run [--answer] --name NAME [--log-dir DIR] -- <its command's arguments>`: what
    /// the service manager starts.
    Run {
        runs: Runs,
        name: String,
        log_dir: Option<PathBuf>,
        run_args: Vec<String>,
    },
}

/// A service name the service manager and a command line both take as it is.
pub fn check_name(name: &str) -> Result<(), String> {
    let usable = !name.is_empty()
        && name.chars().count() <= NAME_MAX_CHARS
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

/// Read the arguments after `service`. The service's own options come before `--`; everything
/// after the first `--` is `run`'s (`answer`'s with `--answer`), passed on untouched (checked by
/// the caller, as that command checks them).
pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some((action, rest)) = args.split_first() else {
        return Err("service needs install | uninstall | run".to_owned());
    };
    let action = action.as_str();
    if !matches!(action, "install" | "uninstall" | "run") {
        return Err(format!(
            "service {action}: expected install | uninstall | run"
        ));
    }
    let (own, run_args) = match rest.iter().position(|arg| arg == "--") {
        Some(at) => (&rest[..at], Some(rest[at + 1..].to_vec())),
        None => (rest, None),
    };
    let mut name = None;
    let mut log_dir = None;
    let mut wait_seconds = None;
    let mut runs = Runs::Follow;
    let mut own = own.iter();
    while let Some(arg) = own.next() {
        let mut value = || {
            own.next()
                .ok_or_else(|| format!("service {action}: {arg} needs a value"))
        };
        match (action, arg.as_str()) {
            (_, "--name") => name = Some(value()?.clone()),
            ("install" | "run", "--log-dir") => log_dir = Some(PathBuf::from(value()?)),
            ("install" | "run", "--answer") => runs = Runs::Answer,
            ("uninstall", "--wait-seconds") => {
                let text = value()?;
                let seconds = text
                    .parse::<u64>()
                    .ok()
                    .filter(|seconds| (1..=3600).contains(seconds))
                    .ok_or_else(|| {
                        format!("--wait-seconds {text}: a number of seconds, 1..3600")
                    })?;
                wait_seconds = Some(seconds);
            }
            _ => return Err(format!("service {action}: unexpected argument {arg}")),
        }
    }
    let name = name.ok_or_else(|| format!("service {action} needs --name NAME"))?;
    check_name(&name)?;
    match (action, run_args) {
        ("install", Some(run_args)) => Ok(Command::Install {
            runs,
            name,
            log_dir,
            run_args,
        }),
        ("run", Some(run_args)) => Ok(Command::Run {
            runs,
            name,
            log_dir,
            run_args,
        }),
        ("uninstall", None) => Ok(Command::Uninstall {
            name,
            wait: Duration::from_secs(wait_seconds.unwrap_or(DEFAULT_WAIT_SECONDS)),
        }),
        ("uninstall", Some(_)) => {
            Err("service uninstall takes no `--` and no run arguments".to_owned())
        }
        _ => Err(format!(
            "service {action}: put `--` between --name NAME and the arguments of `{}`",
            if runs == Runs::Answer {
                "answer"
            } else {
                "run"
            }
        )),
    }
}

/// The arguments the service manager starts the program with: `service run`, the name, the
/// log folder, `--`, then its command's arguments one by one — each its own argument, so a path
/// with spaces stays one (the service manager's library quotes each when it writes the command
/// line).
pub fn launch_arguments(
    runs: Runs,
    name: &str,
    log_dir: &Path,
    run_args: &[String],
) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = ["service", "run"].iter().map(OsString::from).collect();
    if runs == Runs::Answer {
        arguments.push(OsString::from("--answer"));
    }
    arguments.extend(["--name", name, "--log-dir"].iter().map(OsString::from));
    arguments.push(log_dir.as_os_str().to_os_string());
    arguments.push(OsString::from("--"));
    arguments.extend(run_args.iter().map(OsString::from));
    arguments
}

/// The log folder when none is given: `logs` beside the mirror's journal, or `answer`'s state
/// file.
pub fn default_log_dir(beside: &Path) -> PathBuf {
    beside
        .parent()
        .map_or_else(|| PathBuf::from("logs"), |folder| folder.join("logs"))
}

/// The service manager's "stop" (or the machine going down), as the loop sees it.
///
/// Level-triggered: a stop asked for before anybody waits is still seen. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct StopSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl StopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    fn flag(&self) -> MutexGuard<'_, bool> {
        self.inner.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask for the stop. Safe to call more than once, from any thread.
    pub fn request(&self) {
        *self.flag() = true;
        self.inner.1.notify_all();
    }

    pub fn is_requested(&self) -> bool {
        *self.flag()
    }

    /// Wait until a stop is asked for, however long that takes.
    pub fn wait(&self) {
        let mut flag = self.flag();
        while !*flag {
            flag = self
                .inner
                .1
                .wait(flag)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Wait until a stop is asked for or `timeout` passes; `true` when a stop was asked for.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut flag = self.flag();
        while !*flag {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            flag = self
                .inner
                .1
                .wait_timeout(flag, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

type Clock = Box<dyn Fn() -> String + Send + Sync>;
type OpenFile = Option<(String, File)>;

/// The service's log: one file per day, the oldest dropped — the gateway's service log
/// (`rust/prro/src/runtime/service/log.rs`) without its dependencies.
///
/// A line goes to `<dir>/<prefix>-YYYY-MM-DD.log` after its time (RFC 3339, UTC; the day of the
/// file is the day of that time). When a new day's file is opened, only the `keep` newest of
/// OUR files stay; a file without exactly such a name is never touched. A line that cannot be
/// written is lost: the log never stops the mirror.
pub struct DailyLog {
    dir: PathBuf,
    prefix: String,
    keep: usize,
    now: Clock,
    open: Mutex<OpenFile>,
}

impl DailyLog {
    /// A log in `dir`, keeping the `keep` newest days.
    pub fn new(dir: impl Into<PathBuf>, prefix: impl Into<String>, keep: usize) -> Self {
        Self::with_clock(dir, prefix, keep, || rfc3339_utc(SystemTime::now()))
    }

    /// As [`DailyLog::new`], with the time (RFC 3339) taken from `now`.
    pub fn with_clock(
        dir: impl Into<PathBuf>,
        prefix: impl Into<String>,
        keep: usize,
        now: impl Fn() -> String + Send + Sync + 'static,
    ) -> Self {
        Self {
            dir: dir.into(),
            prefix: prefix.into(),
            keep,
            now: Box::new(now),
            open: Mutex::new(None),
        }
    }

    /// The file a day's lines go to (`day`: `YYYY-MM-DD`).
    pub fn file_for(&self, day: &str) -> PathBuf {
        self.dir.join(format!("{}-{day}.log", self.prefix))
    }

    /// Append `text` as a line of its own, after the time.
    pub fn line(&self, text: &str) {
        let _ = self.append(text);
    }

    fn append(&self, text: &str) -> std::io::Result<()> {
        let now = (self.now)();
        let day = now.get(..10).unwrap_or("0000-00-00").to_owned();
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.as_ref().map(|(opened, _)| opened.as_str()) != Some(day.as_str()) {
            *open = None;
            std::fs::create_dir_all(&self.dir)?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.file_for(&day))?;
            *open = Some((day, file));
            self.prune();
        }
        match open.as_mut() {
            Some((_, file)) => writeln!(file, "{now} {text}"),
            None => Ok(()),
        }
    }

    /// The day in the name of one of this log's files; `None` for any other name.
    fn day_of(&self, file_name: &str) -> Option<String> {
        let day = file_name
            .strip_prefix(&self.prefix)?
            .strip_prefix('-')?
            .strip_suffix(".log")?;
        let shaped = day.len() == 10
            && day.char_indices().all(|(at, c)| match at {
                4 | 7 => c == '-',
                _ => c.is_ascii_digit(),
            });
        shaped.then(|| day.to_owned())
    }

    /// Drop this log's files beyond the `keep` newest days.
    fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut ours: Vec<(String, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let day = self.day_of(&entry.file_name().to_string_lossy())?;
                Some((day, entry.path()))
            })
            .collect();
        // `YYYY-MM-DD` sorts by date.
        ours.sort();
        ours.reverse();
        for (_, path) in ours.into_iter().skip(self.keep) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// How long things take in the service. Tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// A call the gateway does not answer: asked again this often (as `run`).
    pub retry: Retry,
    /// How long one POST may take (as `run`).
    pub http_timeout: Duration,
    /// The pause between two passes (as `run --follow`).
    pub between_passes: Duration,
    /// The pause after a pass that failed.
    pub after_failure: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            retry: Retry::default(),
            http_timeout: Duration::from_secs(120),
            between_passes: Duration::from_secs(1),
            after_failure: RETRY_AFTER,
        }
    }
}

/// `run --follow` as the service runs it: pass after pass until the stop.
pub struct Follow<'a, G: Gateway> {
    pub gateway: &'a mut G,
    pub config: &'a Config,
    pub folder: &'a Path,
    pub state: &'a Path,
    pub journal: &'a Path,
    pub heartbeat: Option<&'a Heartbeat>,
    pub timing: &'a Timing,
}

impl<G: Gateway> Follow<'_, G> {
    /// Pass after pass until `stop` is asked for, writing to `log` what `run --follow` prints.
    ///
    /// The stop is seen between two calls: the call in progress is finished and saved first
    /// (the state file is rewritten after every call), the rest is left for the next start. A
    /// pass that fails does NOT end the loop: the reason goes to `log`, and the pass is made
    /// again after `timing.after_failure` — from the call it stopped at, under the same key.
    pub fn until_stopped(&mut self, stop: &StopSignal, log: &dyn Fn(&str)) {
        self.until_stopped_reconciling(stop, log, None);
    }

    /// As [`Self::until_stopped`]; and after every pass (unless a stop is asked for), `reconcile`
    /// compares the shifts the mirror has closed, and what it says goes to `log` as well. It
    /// sends nothing and changes nothing the passes read or write.
    pub fn until_stopped_reconciling(
        &mut self,
        stop: &StopSignal,
        log: &dyn Fn(&str),
        mut reconcile: Option<&mut AutoReconcile>,
    ) {
        while !stop.is_requested() {
            let pause = match self.pass(stop) {
                Ok(counts) => {
                    // As `run --follow`: a pass that did nothing says nothing.
                    if counts != Counts::default() {
                        log(&pass_line(&counts).to_string());
                    }
                    self.timing.between_passes
                }
                Err(error) => {
                    log(&format!(
                        "{error}; trying again in {} s",
                        self.timing.after_failure.as_secs()
                    ));
                    self.timing.after_failure
                }
            };
            if let Some(reconcile) = reconcile.as_deref_mut() {
                if !stop.is_requested() {
                    for line in reconcile.step() {
                        log(&line);
                    }
                }
            }
            if stop.wait_timeout(pause) {
                break;
            }
        }
    }

    fn pass(&mut self, stop: &StopSignal) -> Result<Counts, run::Stop> {
        let files = spool_files(self.folder).inspect_err(|e| {
            if let Some(heartbeat) = self.heartbeat {
                heartbeat.error(kind::SPOOL_READ_FAILED, &e.to_string());
            }
        })?;
        Runner {
            gateway: &mut *self.gateway,
            config: self.config,
            retry: self.timing.retry,
            state_path: self.state,
            journal_path: self.journal,
            heartbeat: self.heartbeat,
        }
        .pass_unless_stopped(&files, &|| stop.is_requested())
    }
}

/// The log's line about a service whose arguments are refused.
pub(crate) fn refused(name: &str, command: &str, message: &str) -> String {
    // The usage text a console shows after a refusal is of no use in the log.
    let reason = message.split("\n\n").next().unwrap_or_default();
    format!("service {name}: its {command} arguments are refused, it stops: {reason}")
}

/// What the service does while it runs: follow the spool with `settings` until `stop`, writing
/// to `log` what `run` would print, each closed shift compared by itself (see [`serve_with`]).
/// Returns the exit code the service manager records: 0 — stopped as asked; [`EXIT_REFUSED`] —
/// `settings` were refused (the reason is in the log) or the heartbeat could not start, where
/// `run` refuses to start too.
pub fn serve(
    name: &str,
    settings: Result<Settings, String>,
    timing: &Timing,
    stop: &StopSignal,
    log: &dyn Fn(&str),
) -> u32 {
    serve_with(name, settings, FollowOptions::default(), timing, stop, log)
}

/// As [`serve`], with `options`: whether each shift the mirror closes is compared by itself
/// (`--no-reconcile` among `run`'s arguments turns it off) and how much the heartbeat carries
/// (`--heartbeat-detail`).
pub fn serve_with(
    name: &str,
    settings: Result<Settings, String>,
    options: FollowOptions,
    timing: &Timing,
    stop: &StopSignal,
    log: &dyn Fn(&str),
) -> u32 {
    let settings = match settings {
        Ok(settings) => settings,
        Err(message) => {
            log(&refused(name, "run", &message));
            return EXIT_REFUSED;
        }
    };
    let reconciled = if options.reconcile_shifts {
        format!(
            "closed shifts compared into {}",
            auto_reconcile::results_path(&settings.journal).display()
        )
    } else {
        "closed shifts not compared (--no-reconcile)".to_owned()
    };
    log(&format!(
        "service {name} started (prro-webcheck-mirror {}): gateway {}, spool {}, state {}, journal {}, {reconciled}, heartbeat detail {}; build {} {}",
        env!("CARGO_PKG_VERSION"),
        settings.gateway,
        settings.folder.display(),
        settings.state.display(),
        settings.journal.display(),
        options.detail.name(),
        crate::build_info::VERSION,
        crate::build_info::TARGET,
    ));
    let code = follow(&settings, options, timing, stop, log);
    log(&format!("service {name} stopped (exit code {code})"));
    code
}

fn follow(
    settings: &Settings,
    options: FollowOptions,
    timing: &Timing,
    stop: &StopSignal,
    log: &dyn Fn(&str),
) -> u32 {
    let mut gateway = settings.gateway_by_register.iter().fold(
        HttpGateway::new(&settings.gateway, timing.http_timeout),
        |gateway, (fiscal_number, base)| gateway.with_register(fiscal_number, base),
    );
    // The heartbeat as `run` keeps it.
    let heartbeat = match settings.heartbeat_dir.as_deref() {
        None => None,
        Some(dir) => match Heartbeat::with_detail(dir, options.detail) {
            Ok(heartbeat) => {
                // The counters since installation, kept in the state folder; the log says
                // what was found (kept ones, none yet, or a file that cannot be read).
                let counters = heartbeat::counters_path(&settings.state);
                log(&heartbeat.keep_counters_in(&counters).words(&counters));
                Some(heartbeat)
            }
            Err(e) => {
                log(&format!("--heartbeat-dir {}: {e}", dir.display()));
                return EXIT_REFUSED;
            }
        },
    };
    let mut reconcile = options
        .reconcile_shifts
        .then(|| AutoReconcile::for_settings(settings, heartbeat.as_ref()));
    let ticker = match &heartbeat {
        None => None,
        Some(beat) => {
            beat.install_panic_hook();
            let _ = beat.write();
            match beat.tick_every(heartbeat::EVERY) {
                Ok(ticker) => Some(ticker),
                Err(e) => {
                    log(&format!("the heartbeat thread could not start: {e}"));
                    return EXIT_REFUSED;
                }
            }
        }
    };
    Follow {
        gateway: &mut gateway,
        config: &settings.config,
        folder: &settings.folder,
        state: &settings.state,
        journal: &settings.journal,
        heartbeat: heartbeat.as_ref(),
        timing,
    }
    .until_stopped_reconciling(stop, log, reconcile.as_mut());
    drop(ticker);
    if let Some(beat) = &heartbeat {
        beat.stop();
    }
    0
}
