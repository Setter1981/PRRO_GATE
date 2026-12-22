// Copied from windows/webcheck-mirror/src/service.rs (its shift comparison and counters file left
// out; `Unhurried` and the permanent refusals are this mirror's own). A fix there belongs here too.

//! The mirror as a Windows service: `run --follow` without a console window that somebody could
//! close, started with Windows, stopped gracefully by the service manager.
//!
//! * `maria304-mirror service install --name NAME [--log-dir DIR] -- <run's arguments>`
//!   registers the service (automatic start, started again after a crash);
//! * the service manager then starts `maria304-mirror service run --name NAME --log-dir DIR
//!   -- <run's arguments>`, which follows the spool folder as `run --follow` does, with two
//!   differences: a pass that fails for a reason that can pass by itself (the gateway not
//!   reached, a file that cannot be read or written) is tried again after [`RETRY_AFTER`]
//!   instead of ending the program, and what `run` prints goes to
//!   `DIR\maria304-mirror-service-YYYY-MM-DD.log` (a service has no console);
//! * `maria304-mirror service uninstall --name NAME` stops it gracefully and takes it off
//!   the list of services; the state file, the journal and the logs are not touched.
//!
//! What cannot mend by itself — arguments `run` refuses, a register its gateway says is not a
//! test one, a damaged state file ([`Stop::is_permanent`]) — goes to the log in one line and the
//! service stops with [`EXIT_REFUSED`].
//!
//! What is here does not depend on Windows (the service's command line, its log, the loop it
//! runs, the stop signal); what talks to the service manager is `service_windows`, compiled on
//! Windows only — the same split as the gateway's (`rust/prro/src/runtime/service/`).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::heartbeat::{self, kind, rfc3339_utc, Heartbeat};
use crate::run::{
    from_now_line, pass_line, Config, Counts, Gateway, HttpGateway, Reply, Retry, Runner, Settings,
    Stop,
};
use crate::spool::spool_files;

/// Log files are `<LOG_PREFIX>-YYYY-MM-DD.log`.
pub const LOG_PREFIX: &str = "maria304-mirror-service";
/// How many days of log files are kept.
pub const LOG_KEEP_DAYS: usize = 30;
/// How long the service waits after a pass that failed before it tries again: the gateway may
/// be restarting or being updated.
pub const RETRY_AFTER: Duration = Duration::from_secs(20);
/// What the service manager is told a stop may take.
pub const STOP_WAIT_HINT: Duration = Duration::from_secs(30);
/// How long a stop waits for the gateway's answer to the request in progress before leaving it
/// ([`Unhurried`]) — within [`STOP_WAIT_HINT`].
pub const STOP_GRACE: Duration = Duration::from_secs(20);
/// How long `service uninstall` waits for the graceful stop when not told.
pub const DEFAULT_WAIT_SECONDS: u64 = 90;
/// The longest service name accepted.
pub const NAME_MAX_CHARS: usize = 80;
/// The exit code of a service that stopped by itself because its settings are refused (the
/// code `run` exits with in a console).
pub const EXIT_REFUSED: u32 = 2;

/// A `service` command, read from the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `service install --name NAME [--log-dir DIR] -- <run's arguments>`.
    Install {
        name: String,
        log_dir: Option<PathBuf>,
        run_args: Vec<String>,
    },
    /// `service uninstall --name NAME [--wait-seconds N]`.
    Uninstall { name: String, wait: Duration },
    /// `service run --name NAME [--log-dir DIR] -- <run's arguments>`: what the service manager
    /// starts.
    Run {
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
/// after the first `--` is `run`'s, passed on untouched (checked by the caller, as `run` checks
/// them).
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
    let mut own = own.iter();
    while let Some(arg) = own.next() {
        let mut value = || {
            own.next()
                .ok_or_else(|| format!("service {action}: {arg} needs a value"))
        };
        match (action, arg.as_str()) {
            (_, "--name") => name = Some(value()?.clone()),
            ("install" | "run", "--log-dir") => log_dir = Some(PathBuf::from(value()?)),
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
            name,
            log_dir,
            run_args,
        }),
        ("run", Some(run_args)) => Ok(Command::Run {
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
            "service {action}: put `--` between --name NAME and the arguments of `run`"
        )),
    }
}

/// The arguments the service manager starts the program with: `service run`, the name, the
/// log folder, `--`, then `run`'s arguments one by one — each its own argument, so a path with
/// spaces stays one (the service manager's library quotes each when it writes the command line).
pub fn launch_arguments(name: &str, log_dir: &Path, run_args: &[String]) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = ["service", "run", "--name", name, "--log-dir"]
        .iter()
        .map(OsString::from)
        .collect();
    arguments.push(log_dir.as_os_str().to_os_string());
    arguments.push(OsString::from("--"));
    arguments.extend(run_args.iter().map(OsString::from));
    arguments
}

/// The log folder when none is given: `logs` beside the journal.
pub fn default_log_dir(journal: &Path) -> PathBuf {
    journal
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
    /// A command the gateway does not answer: asked again this often (as `run`).
    pub retry: Retry,
    /// How long one request may take (as `run`).
    pub http_timeout: Duration,
    /// How long a stop waits for the request in progress.
    pub stop_grace: Duration,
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
            stop_grace: STOP_GRACE,
            between_passes: Duration::from_secs(1),
            after_failure: RETRY_AFTER,
        }
    }
}

/// A gateway whose request in progress does not hold up a stop: once a stop is asked for, its
/// answer is waited for `grace` longer, then it is left without one. That is safe — the
/// operation is not done, and the next start sends it again under the same key: the gateway
/// replays what it did, or does it then. Without a stop the wait is the gateway client's own.
pub struct Unhurried<G> {
    inner: G,
    stop: StopSignal,
    grace: Duration,
}

impl<G: Gateway + Clone + Send + 'static> Unhurried<G> {
    pub fn new(inner: G, stop: StopSignal, grace: Duration) -> Self {
        Self { inner, stop, grace }
    }

    fn ask(
        &self,
        request: impl FnOnce(&mut G) -> Result<Reply, String> + Send + 'static,
    ) -> Result<Reply, String> {
        const LOOK_EVERY: Duration = Duration::from_millis(50);
        let (answer, answered) = mpsc::channel();
        let mut gateway = self.inner.clone();
        std::thread::Builder::new()
            .name("gateway-request".to_owned())
            .spawn(move || {
                let _ = answer.send(request(&mut gateway));
            })
            .map_err(|e| format!("the request's thread could not start: {e}"))?;
        let mut leave_at: Option<Instant> = None;
        loop {
            match answered.recv_timeout(LOOK_EVERY) {
                Ok(reply) => return reply,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("the request ended without an answer".to_owned())
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if self.stop.is_requested() {
                let leave_at = *leave_at.get_or_insert_with(|| Instant::now() + self.grace);
                if Instant::now() >= leave_at {
                    return Err("left without an answer: a stop was asked for".to_owned());
                }
            }
        }
    }
}

impl<G: Gateway + Clone + Send + 'static> Gateway for Unhurried<G> {
    fn post(&mut self, register: &str, command: &Value) -> Result<Reply, String> {
        let (register, command) = (register.to_owned(), command.clone());
        self.ask(move |gateway| gateway.post(&register, &command))
    }

    fn status(&mut self, register: &str) -> Result<Reply, String> {
        let register = register.to_owned();
        self.ask(move |gateway| gateway.status(&register))
    }

    fn wait_busy(&mut self, pause: Duration, stop_requested: &dyn Fn() -> bool) -> bool {
        self.inner.wait_busy(pause, stop_requested)
    }
}

/// `run --follow` as the service runs it: pass after pass until the stop.
pub struct Follow<'a, G: Gateway> {
    pub gateway: &'a mut G,
    pub config: &'a Config,
    pub folder: &'a Path,
    pub state: &'a Path,
    pub journal: &'a Path,
    /// `--from-now`, until it has been done.
    pub from_now: bool,
    pub heartbeat: Option<&'a Heartbeat>,
    pub timing: &'a Timing,
}

impl<G: Gateway> Follow<'_, G> {
    /// Pass after pass until `stop` is asked for, writing to `log` what `run --follow` prints.
    /// The exit code: 0 — stopped as asked; [`EXIT_REFUSED`] — a failure that cannot mend by
    /// itself ([`Stop::is_permanent`]), its reason in `log`.
    ///
    /// The stop is seen between two operations and in every wait: the request in progress is
    /// finished first (the state file is rewritten after every operation), the rest is left for
    /// the next start. Any other failure does NOT end the loop: the reason goes to `log`, and
    /// the pass is made again after `timing.after_failure` — from the operation it stopped at,
    /// under the same key.
    pub fn until_stopped(&mut self, stop: &StopSignal, log: &dyn Fn(&str)) -> u32 {
        // Registers whose gateway said they are test ones: asked once per process, as `run`.
        let mut verified = BTreeSet::new();
        while !stop.is_requested() {
            let pause = match self.pass(stop, &mut verified, log) {
                Ok(counts) => {
                    // As `run --follow`: a pass that did nothing says nothing.
                    if !counts.is_empty() {
                        log(&pass_line(&counts).to_string());
                    }
                    self.timing.between_passes
                }
                Err(error) if error.is_permanent() => {
                    log(&format!(
                        "{error}; waiting would not mend it, the service stops"
                    ));
                    return EXIT_REFUSED;
                }
                Err(error) => {
                    log(&format!(
                        "{error}; trying again in {} s",
                        self.timing.after_failure.as_secs()
                    ));
                    self.timing.after_failure
                }
            };
            if stop.wait_timeout(pause) {
                break;
            }
        }
        0
    }

    fn pass(
        &mut self,
        stop: &StopSignal,
        verified: &mut BTreeSet<String>,
        log: &dyn Fn(&str),
    ) -> Result<Counts, Stop> {
        let files = spool_files(self.folder).map_err(|e| {
            if let Some(heartbeat) = self.heartbeat {
                heartbeat.error(kind::SPOOL_READ_FAILED, &e.to_string());
            }
            Stop::Spool(e)
        })?;
        let mut runner = Runner {
            gateway: &mut *self.gateway,
            config: self.config,
            retry: self.timing.retry,
            state_path: self.state,
            journal_path: self.journal,
            verified,
            heartbeat: self.heartbeat,
            stop_requested: &|| stop.is_requested(),
        };
        if self.from_now {
            let left_out = runner.start_from_now(&files)?;
            // Done — or not needed: a state file is there.
            self.from_now = false;
            if let Some(operations) = left_out {
                log(&from_now_line(operations).to_string());
            }
        }
        runner.pass(&files)
    }
}

/// What the service does while it runs: follow the spool with `settings` until `stop`, writing
/// to `log` what `run` would print. Returns the exit code the service manager records: 0 —
/// stopped as asked; [`EXIT_REFUSED`] — `settings` were refused, the heartbeat could not start,
/// or the run met what cannot mend by itself (the reason is in the log).
pub fn serve(
    name: &str,
    settings: Result<Settings, String>,
    timing: &Timing,
    stop: &StopSignal,
    log: &dyn Fn(&str),
) -> u32 {
    let settings = match settings {
        Ok(settings) => settings,
        Err(message) => {
            // The usage text a console shows after a refusal is of no use in the log.
            let reason = message.split("\n\n").next().unwrap_or_default();
            log(&format!(
                "service {name}: its run arguments are refused, it stops: {reason}"
            ));
            return EXIT_REFUSED;
        }
    };
    let gateways: Vec<String> = settings
        .gateways
        .iter()
        .map(|(register, base)| format!("{register}={base}"))
        .collect();
    log(&format!(
        "service {name} started: gateway {}, spool {}, state {}, journal {}; build {} {}",
        gateways.join(" "),
        settings.folder.display(),
        settings.state.display(),
        settings.journal.display(),
        crate::BUILD_IDENTITY,
        crate::BUILD_TARGET,
    ));
    let code = follow(&settings, timing, stop, log);
    log(&format!("service {name} stopped (exit code {code})"));
    code
}

fn follow(settings: &Settings, timing: &Timing, stop: &StopSignal, log: &dyn Fn(&str)) -> u32 {
    let mut gateway = Unhurried::new(
        HttpGateway::new(settings.gateways.clone(), timing.http_timeout),
        stop.clone(),
        timing.stop_grace,
    );
    // The heartbeat as `run` keeps it.
    let heartbeat = match settings.heartbeat_dir.as_deref() {
        None => None,
        Some(dir) => match Heartbeat::new(dir) {
            Ok(heartbeat) => Some(heartbeat),
            Err(e) => {
                log(&format!("--heartbeat-dir {}: {e}", dir.display()));
                return EXIT_REFUSED;
            }
        },
    };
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
    let code = Follow {
        gateway: &mut gateway,
        config: &settings.config,
        folder: &settings.folder,
        state: &settings.state,
        journal: &settings.journal,
        from_now: settings.from_now,
        heartbeat: heartbeat.as_ref(),
        timing,
    }
    .until_stopped(stop, log);
    drop(ticker);
    if let Some(beat) = &heartbeat {
        beat.stop();
    }
    code
}
