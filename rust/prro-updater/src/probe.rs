//! `prro-updater probe scheduler` (slice K3a): prove this PC's job scheduler, and remove
//! everything the proof created.
//!
//! Slice K3 will make the update service update itself with a probation: before handing over
//! to a new build, the old build registers a job that runs a copy of itself (the "judge") at
//! every boot and every 15 minutes as the system account — and it must PROVE the scheduler
//! before it trusts it. This command is that proof, on its own, by hand or from an installer:
//!
//! 1. a job `PrroUpdaterProbe-<8 hex>` is registered ([`crate::scheduler::task_xml`]: system
//!    account, a boot trigger, every 15 minutes) whose action is THIS program,
//!    `probe-mark --nonce <32 hex>`;
//! 2. the scheduler is asked to run it now, and the job's mark —
//!    `<state>/probe/mark-<nonce>.json`, written by `probe-mark` — must appear within the wait
//!    (`--wait-seconds`, default 60, 5 to 600);
//! 3. the job is read back: its action exactly this program and these arguments, the system
//!    account (by the `UserId` read back, `S-1-5-18` — not by the mark's `USERNAME`, which for
//!    the system account is the PC's name with `$`), both triggers there and enabled, the
//!    15-minute repetition without end, the job enabled;
//! 4. who may change the job is read from its file's ACL: the system account and the
//!    administrators only;
//! 5. ALWAYS, whatever failed: the job is deleted (if it is there) and seen gone, the mark is
//!    removed, the scheduler's own temporary files are removed by the scheduler code itself
//!    ([`crate::scheduler::tools`]), and the `probe` folder is removed if this run made it and
//!    it is empty. A cleanup that fails is its own line, and makes the result NOT PROVEN.
//!
//! The output is one `key=value` line each, in a fixed order, every line always there (a step
//! not reached says `not reached`); the last is `result=PROVEN`, `result=NOT PROVEN: <the first
//! thing missing>` or `result=NOT SUPPORTED on this platform yet`. Exit 0 only for PROVEN.
//!
//! **What it proves:** that on this PC, now, the scheduler accepts this kind of job, runs it as
//! the system account when asked, holds exactly what was registered, and lets only the system
//! and the administrators change it. **What it cannot prove:** that the triggers keep firing
//! tomorrow (the 15-minute firing and the firing at boot were seen by hand on the Vista PC,
//! not by this command); and that an ordinary user cannot change the job on a PC where the
//! cashier's account IS an administrator with UAC off — seen on the site: there only the
//! signatures protect, not folder or job rights.
//!
//! **What it creates and removes:** one job of the scheduler and one mark file (both
//! removed), two temporary files of the Windows scheduler code in the `probe` folder (the job's
//! definition and the saved ACL, each removed right after use), the `probe` folder itself if it
//! was not there (removed when empty). A job instance the 15-minute trigger starts while the
//! probe runs writes nothing more (`create_new`: the mark is there or was removed after the
//! job was deleted) — at worst a second mark file stays behind if such an instance outlives
//! the deletion of its job.
//!
//! **Verified and not:**
//! - the recipe by hand on Windows Vista SP2, 32-bit (create from XML, run now, read back,
//!   the 15-minute firing to within 0.05 s, the firing 31 s after a reboot, as
//!   `nt authority\system`) — verified by hand, 2026-12-19;
//! - this program's own run of it on Vista — NOT verified until it is run there;
//! - `icacls <file> /save` on Vista — NOT verified (the hand probe ran plain `icacls <file>`);
//! - the owner of the job's file: `icacls /save` saves the DACL only, so the owner is not read
//!   and not judged; the protection line says so;
//! - on other platforms nothing is implemented yet: `NOT SUPPORTED on this platform yet`.

use std::ffi::OsString;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use prro_release_trust::to_hex;
use sha2::{Digest, Sha256};

use crate::scheduler::{judge_job, judge_protection, JobSpec, Missing, Scheduler, SchedulerError};

/// The folder of the probe's files inside the state folder.
pub const PROBE_DIR: &str = "probe";

/// The probe's job's name: this, then the nonce's first 8 hex digits.
pub const JOB_PREFIX: &str = "PrroUpdaterProbe-";

/// How often the mark is looked for.
pub const POLL: Duration = Duration::from_millis(500);

/// `--wait-seconds`: its default and the values it takes.
pub const DEFAULT_WAIT_SECONDS: u64 = 60;
pub const WAIT_SECONDS: RangeInclusive<u64> = 5..=600;

/// The probe's job's description.
pub const DESCRIPTION: &str = "prro-updater probe of the job scheduler: runs `prro-updater \
     probe-mark` once; the probe removes this job itself";

/// Time and waiting, so that the tests wait no real time.
pub trait Clock {
    /// The time since a fixed start.
    fn now(&self) -> Duration;
    fn sleep(&self, duration: Duration);
}

/// The real clock.
pub struct RealClock(Instant);

impl RealClock {
    pub fn started() -> RealClock {
        RealClock(Instant::now())
    }
}

impl Clock for RealClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[cfg(test)]
pub use fake_clock::FakeClock;

#[cfg(test)]
mod fake_clock {
    use super::Clock;
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    type OnSleep = Box<dyn FnMut(Duration)>;

    /// A clock for the tests: sleeping only moves it on, and may do something at the new time.
    #[derive(Default)]
    pub struct FakeClock {
        now: Cell<Duration>,
        on_sleep: RefCell<Option<OnSleep>>,
    }

    impl FakeClock {
        /// `on_sleep` is called with the new time after every sleep.
        pub fn with(on_sleep: impl FnMut(Duration) + 'static) -> FakeClock {
            FakeClock {
                now: Cell::new(Duration::ZERO),
                on_sleep: RefCell::new(Some(Box::new(on_sleep))),
            }
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.now.get()
        }
        fn sleep(&self, duration: Duration) {
            self.now.set(self.now.get() + duration);
            if let Some(on_sleep) = self.on_sleep.borrow_mut().as_mut() {
                on_sleep(self.now.get());
            }
        }
    }
}

/// A nonce: exactly 32 lowercase hex digits (it names a file and a job: nothing else passes).
pub fn is_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A fresh nonce: SHA-256 over two keyed hashes of the standard library's per-process random
/// keys (the system's random source, the one every `HashMap` of the program already uses —
/// also on Vista), the time, the process id, the address of a stack variable and a counter.
/// It names a file and a job; it is not a secret.
pub fn fresh_nonce() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut digest = Sha256::new();
    for round in 0..2u64 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(round);
        digest.update(hasher.finish().to_le_bytes());
    }
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    digest.update(since_epoch.to_le_bytes());
    digest.update(std::process::id().to_le_bytes());
    let local = 0u8;
    digest.update((std::ptr::addr_of!(local) as usize).to_le_bytes());
    digest.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    to_hex(&digest.finalize()[..16])
}

/// The probe's job's name for a nonce.
pub fn job_name(nonce: &str) -> String {
    format!("{JOB_PREFIX}{}", &nonce[..8.min(nonce.len())])
}

/// The mark file of a nonce.
pub fn mark_file(probe_dir: &Path, nonce: &str) -> PathBuf {
    probe_dir.join(format!("mark-{nonce}.json"))
}

/// What `probe-mark` wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub nonce: String,
    pub pid: u64,
    pub username: Option<String>,
    pub userdomain: Option<String>,
    pub time: String,
}

impl Mark {
    /// `USERDOMAIN\USERNAME` as found, for information only.
    pub fn account(&self) -> String {
        match (&self.userdomain, &self.username) {
            (Some(domain), Some(user)) => format!("{domain}\\{user}"),
            (None, Some(user)) => user.clone(),
            _ => "unknown".into(),
        }
    }
}

/// `probe-mark`: write `<probe dir>/mark-<nonce>.json` — a NEW file (one already there is
/// refused), in a folder that must be there (it is the probe's) — with the nonce, the process
/// id, the environment's `USERNAME` and `USERDOMAIN` (or null) and the time.
pub fn write_mark(
    probe_dir: &Path,
    nonce: &str,
    env_var: &dyn Fn(&str) -> Option<OsString>,
    now: DateTime<Utc>,
) -> Result<PathBuf, String> {
    use std::io::Write;
    if !is_nonce(nonce) {
        return Err(format!("{nonce:?} is not 32 lowercase hex digits"));
    }
    let path = mark_file(probe_dir, nonce);
    let var = |name: &str| env_var(name).map(|v| v.to_string_lossy().into_owned());
    let bytes = serde_json::to_vec(&serde_json::json!({
        "nonce": nonce,
        "pid": std::process::id(),
        "username": var("USERNAME"),
        "userdomain": var("USERDOMAIN"),
        "time": now.to_rfc3339(),
    }))
    .map_err(|e| e.to_string())?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| f.write_all(&bytes).and_then(|()| f.sync_all()))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// Read a mark: `None` when there is none yet; an error when the file is there but is not (yet)
/// a whole mark of this nonce.
pub fn read_mark(path: &Path, nonce: &str) -> Option<Result<Mark, String>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(e.to_string())),
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(e) => return Some(Err(format!("not a mark: {e}"))),
    };
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    if text("nonce").as_deref() != Some(nonce) {
        return Some(Err("it names another nonce".into()));
    }
    Some(Ok(Mark {
        nonce: nonce.to_string(),
        pid: value.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
        username: text("username"),
        userdomain: text("userdomain"),
        time: text("time").unwrap_or_default(),
    }))
}

/// What one run of the probe takes.
pub struct Probe<'a> {
    pub scheduler: &'a dyn Scheduler,
    pub clock: &'a dyn Clock,
    /// `<state>/probe/`.
    pub probe_dir: &'a Path,
    /// This program's own path (`current_exe`): the job's program.
    pub program: Option<PathBuf>,
    pub nonce: &'a str,
    pub wait: Duration,
    /// `windows`, `linux`, `macos`.
    pub platform: &'a str,
    pub target: &'a str,
}

/// The verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Proven,
    /// The first thing missing, as `<line>: <what it says>`.
    NotProven(String),
    NotSupported,
}

/// The lines and the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub lines: Vec<String>,
    pub verdict: Verdict,
}

/// One step's line.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    Done(String),
    Missing(String),
    NotReached,
}

impl Line {
    fn text(&self) -> &str {
        match self {
            Line::Done(text) | Line::Missing(text) => text,
            Line::NotReached => "not reached",
        }
    }
}

/// The steps' lines, in the order they are printed.
struct Lines {
    created: Line,
    run_now: Line,
    mark: Line,
    action: Line,
    account: Line,
    triggers: Line,
    enabled: Line,
    protection: Line,
    removed: Line,
}

impl Lines {
    fn in_order(&self) -> [(&'static str, &Line); 9] {
        [
            ("created", &self.created),
            ("run_now", &self.run_now),
            ("mark", &self.mark),
            ("read_back.action", &self.action),
            ("read_back.account", &self.account),
            ("read_back.triggers", &self.triggers),
            ("read_back.enabled", &self.enabled),
            ("read_back.protection", &self.protection),
            ("removed", &self.removed),
        ]
    }
}

/// Prove the scheduler (the module's documentation says how) and remove what the proof made.
pub fn probe_scheduler(probe: &Probe) -> Report {
    let name = job_name(probe.nonce);
    let mut lines = Lines {
        created: Line::NotReached,
        run_now: Line::NotReached,
        mark: Line::NotReached,
        action: Line::NotReached,
        account: Line::NotReached,
        triggers: Line::NotReached,
        enabled: Line::NotReached,
        protection: Line::NotReached,
        removed: Line::NotReached,
    };
    let mut unsupported = false;
    let mut attempted = false;
    let mut made_dir = false;
    // A job of this name that is already there is not this run's: never replaced, never removed.
    match probe.scheduler.exists(&name) {
        Err(SchedulerError::NotSupported { .. }) => {
            unsupported = true;
            lines.created = Line::Missing("no: not supported on this platform yet".into());
        }
        Err(e) => {
            lines.created = Line::Missing(format!(
                "no: cannot ask the scheduler whether {name} is there: {e}"
            ))
        }
        Ok(true) => {
            lines.created = Line::Missing(format!(
                "no: a job named {name} is already there (not this run's; left as it is)"
            ))
        }
        Ok(false) => {
            attempted = steps(probe, &name, &mut lines, &mut made_dir, &mut unsupported);
        }
    }
    lines.removed = clean_up(probe, &name, attempted, made_dir);
    let verdict = if unsupported {
        Verdict::NotSupported
    } else {
        match lines
            .in_order()
            .iter()
            .find(|(_, line)| matches!(line, Line::Missing(_)))
        {
            Some((key, line)) => Verdict::NotProven(format!("{key}: {}", line.text())),
            None => Verdict::Proven,
        }
    };
    let mut out = vec![
        "probe=scheduler".to_string(),
        format!("platform={} target={}", probe.platform, probe.target),
        format!("job={name}"),
    ];
    out.extend(
        lines
            .in_order()
            .iter()
            .map(|(key, line)| format!("{key}={}", line.text())),
    );
    out.push(match &verdict {
        Verdict::Proven => "result=PROVEN".to_string(),
        Verdict::NotProven(first) => format!("result=NOT PROVEN: {first}"),
        Verdict::NotSupported => "result=NOT SUPPORTED on this platform yet".to_string(),
    });
    Report {
        lines: out,
        verdict,
    }
}

/// Create, run, wait for the mark, read back, protection. True when `create` was asked (so
/// the clean-up must look for the job).
fn steps(
    probe: &Probe,
    name: &str,
    lines: &mut Lines,
    made_dir: &mut bool,
    unsupported: &mut bool,
) -> bool {
    let Some(program) = probe.program.clone().filter(|p| p.is_absolute()) else {
        lines.created =
            Line::Missing("no: this program's own path is not known as an absolute path".into());
        return false;
    };
    let existed = probe.probe_dir.is_dir();
    if let Err(e) = std::fs::create_dir_all(probe.probe_dir) {
        lines.created = Line::Missing(format!(
            "no: the probe's folder {}: {e}",
            probe.probe_dir.display()
        ));
        return false;
    }
    *made_dir = !existed;
    let spec = JobSpec {
        name: name.to_string(),
        program,
        arguments: vec![
            "probe-mark".into(),
            "--nonce".into(),
            probe.nonce.to_string(),
        ],
        description: DESCRIPTION.into(),
    };
    match probe.scheduler.create(&spec) {
        Ok(()) => lines.created = Line::Done("yes".into()),
        Err(SchedulerError::NotSupported { .. }) => {
            *unsupported = true;
            lines.created = Line::Missing("no: not supported on this platform yet".into());
            return false;
        }
        Err(e @ SchedulerError::Exited { .. }) => {
            lines.created = Line::Missing(format!(
                "no: {e}; creating a job that runs as the system account needs an \
                 administrator prompt"
            ));
            return true;
        }
        Err(e) => {
            lines.created = Line::Missing(format!("no: {e}"));
            return true;
        }
    }
    match probe.scheduler.run_now(name) {
        Ok(()) => {
            lines.run_now = Line::Done("yes".into());
            lines.mark = wait_for_mark(probe);
        }
        Err(e) => lines.run_now = Line::Missing(format!("no: {e}")),
    }
    match probe.scheduler.read_back(name) {
        Ok(facts) => {
            let missing = judge_job(&spec, &facts);
            let first = |pick: fn(&Missing) -> bool| missing.iter().find(|m| pick(m));
            lines.action = match first(|m| matches!(m, Missing::Action(_))) {
                Some(m) => Line::Missing(m.text()),
                None => Line::Done("exact".into()),
            };
            lines.account = match first(|m| matches!(m, Missing::Account(_))) {
                Some(m) => Line::Missing(m.text()),
                None => Line::Done("system".into()),
            };
            let triggers: Vec<String> = missing
                .iter()
                .filter(|m| matches!(m, Missing::BootTrigger(_) | Missing::TimeTrigger(_)))
                .map(Missing::text)
                .collect();
            lines.triggers = if triggers.is_empty() {
                Line::Done("boot + every 15 minutes".into())
            } else {
                Line::Missing(format!("missing: {}", triggers.join("; ")))
            };
            lines.enabled = match first(|m| matches!(m, Missing::Disabled)) {
                Some(m) => Line::Missing(m.text()),
                None => Line::Done("yes".into()),
            };
        }
        Err(e) => {
            let not_read = format!("not read: {e}");
            lines.action = Line::Missing(not_read.clone());
            lines.account = Line::Missing(not_read.clone());
            lines.triggers = Line::Missing(not_read.clone());
            lines.enabled = Line::Missing(not_read);
        }
    }
    lines.protection = match probe.scheduler.protection(name) {
        Ok(protection) => {
            let missing = judge_protection(&protection);
            if !missing.is_empty() {
                Line::Missing(
                    missing
                        .iter()
                        .map(Missing::text)
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            } else if protection.owner.is_some() {
                Line::Done("system and administrators only".into())
            } else {
                Line::Done(
                    "system and administrators only (the owner is not in the saved ACL: not \
                     checked)"
                        .into(),
                )
            }
        }
        Err(e) => Line::Missing(format!("not read: {e}")),
    };
    true
}

/// Poll for the job's mark every [`POLL`] up to the wait.
fn wait_for_mark(probe: &Probe) -> Line {
    let path = mark_file(probe.probe_dir, probe.nonce);
    let start = probe.clock.now();
    let mut problem = None;
    loop {
        match read_mark(&path, probe.nonce) {
            Some(Ok(mark)) => {
                let waited = probe.clock.now().saturating_sub(start);
                return Line::Done(format!(
                    "seen after {:.1} s, account {}",
                    waited.as_secs_f64(),
                    mark.account()
                ));
            }
            Some(Err(why)) => problem = Some(why),
            None => {}
        }
        if probe.clock.now().saturating_sub(start) >= probe.wait {
            let seconds = probe.wait.as_secs();
            return Line::Missing(match problem {
                None => format!("not seen in {seconds} s"),
                Some(why) => format!(
                    "not seen in {seconds} s (a mark file is there but does not read: {why})"
                ),
            });
        }
        probe.clock.sleep(POLL);
    }
}

/// Delete the job (if there) and see it gone; remove the mark; remove the probe folder if this
/// run made it and it is empty.
fn clean_up(probe: &Probe, name: &str, attempted: bool, made_dir: bool) -> Line {
    let mut problems = Vec::new();
    if attempted {
        match probe.scheduler.exists(name) {
            Ok(false) => {}
            Ok(true) => match probe.scheduler.delete(name) {
                Err(e) => problems.push(format!("the job is still there: {e}")),
                Ok(()) => match probe.scheduler.exists(name) {
                    Ok(false) => {}
                    Ok(true) => problems.push("the job is still there after it was deleted".into()),
                    Err(e) => problems.push(format!("cannot tell whether the job is gone: {e}")),
                },
            },
            Err(e) => {
                // Delete it anyway; whether it is gone is still not known.
                let _ = probe.scheduler.delete(name);
                problems.push(format!("cannot tell whether the job is gone: {e}"));
            }
        }
    }
    let mark = mark_file(probe.probe_dir, probe.nonce);
    match std::fs::remove_file(&mark) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            problems.push(format!("the mark {}: {e}", mark.display()))
        }
        _ => {}
    }
    if made_dir {
        // Not empty: something else is there, and stays.
        let _ = std::fs::remove_dir(probe.probe_dir);
    }
    match (problems.is_empty(), attempted) {
        (true, true) => Line::Done("yes".into()),
        (true, false) => Line::Done("yes: nothing was created".into()),
        (false, _) => Line::Missing(format!("no: {}", problems.join("; "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::fake::{Call, FakeScheduler};
    use crate::scheduler::{JobFacts, Protection, Unsupported};
    use std::cell::RefCell;
    use std::rc::Rc;

    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    const JOB: &str = "PrroUpdaterProbe-01234567";
    const TARGET: &str = "x86_64-pc-windows-gnu";

    struct Rig {
        _dir: tempfile::TempDir,
        probe_dir: PathBuf,
        program: PathBuf,
    }

    impl Rig {
        fn new() -> Rig {
            let (dir, base) = crate::record::tests::real_dir();
            Rig {
                _dir: dir,
                probe_dir: base.join("state").join(PROBE_DIR),
                program: base.join("bin").join("prro-updater.exe"),
            }
        }

        /// The fake's job writes its mark, as `probe-mark` would as the system account.
        fn marking(&self, mut fake: FakeScheduler) -> FakeScheduler {
            let dir = self.probe_dir.clone();
            fake.on_run = Some(Box::new(move |job: &JobSpec| {
                write_mark(&dir, &job.arguments[2], &system_env, now()).unwrap();
            }));
            fake
        }

        fn run(&self, scheduler: &dyn Scheduler, clock: &dyn Clock) -> Report {
            probe_scheduler(&Probe {
                scheduler,
                clock,
                probe_dir: &self.probe_dir,
                program: Some(self.program.clone()),
                nonce: NONCE,
                wait: Duration::from_secs(60),
                platform: "windows",
                target: TARGET,
            })
        }
    }

    fn system_env(name: &str) -> Option<OsString> {
        match name {
            "USERNAME" => Some("PC$".into()),
            "USERDOMAIN" => Some("WORKGROUP".into()),
            _ => None,
        }
    }

    fn now() -> DateTime<Utc> {
        "2026-12-19T10:00:00Z".parse().unwrap()
    }

    fn line<'a>(report: &'a Report, key: &str) -> &'a str {
        let prefix = format!("{key}=");
        report
            .lines
            .iter()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no {key} in {:?}", report.lines))
    }

    fn calls(fake: &FakeScheduler) -> Vec<Call> {
        fake.calls.borrow().clone()
    }

    /// The clean-up was done: the job asked for after the steps and deleted when it was there,
    /// no job left, no mark left, the probe folder (made by the run) gone.
    fn cleaned_up(rig: &Rig, fake: &FakeScheduler) {
        assert!(fake.jobs.borrow().is_empty(), "a job is left");
        assert!(
            !mark_file(&rig.probe_dir, NONCE).exists(),
            "the mark is left"
        );
        assert!(!rig.probe_dir.exists(), "the probe folder is left");
        let calls = calls(fake);
        assert!(
            calls.contains(&Call::Delete(JOB.into())),
            "no delete: {calls:?}"
        );
    }

    #[test]
    fn the_happy_path_is_proven_and_leaves_nothing() {
        let rig = Rig::new();
        let fake = rig.marking(FakeScheduler::default());
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(
            report.lines,
            vec![
                "probe=scheduler",
                "platform=windows target=x86_64-pc-windows-gnu",
                "job=PrroUpdaterProbe-01234567",
                "created=yes",
                "run_now=yes",
                "mark=seen after 0.0 s, account WORKGROUP\\PC$",
                "read_back.action=exact",
                "read_back.account=system",
                "read_back.triggers=boot + every 15 minutes",
                "read_back.enabled=yes",
                "read_back.protection=system and administrators only",
                "removed=yes",
                "result=PROVEN",
            ]
        );
        assert_eq!(report.verdict, Verdict::Proven);
        assert_eq!(
            calls(&fake),
            vec![
                Call::Exists(JOB.into()),
                Call::Create(JOB.into()),
                Call::RunNow(JOB.into()),
                Call::ReadBack(JOB.into()),
                Call::Protection(JOB.into()),
                Call::Exists(JOB.into()),
                Call::Delete(JOB.into()),
                Call::Exists(JOB.into()),
            ]
        );
        cleaned_up(&rig, &fake);
    }

    /// The job registered is this program, `probe-mark --nonce <nonce>`, under the probe's name.
    #[test]
    fn the_job_runs_this_program_with_the_nonce() {
        let rig = Rig::new();
        let seen = Rc::new(RefCell::new(None));
        let mut fake = rig.marking(FakeScheduler::default());
        let keep = seen.clone();
        let dir = rig.probe_dir.clone();
        fake.on_run = Some(Box::new(move |job: &JobSpec| {
            *keep.borrow_mut() = Some(job.clone());
            write_mark(&dir, &job.arguments[2], &system_env, now()).unwrap();
        }));
        rig.run(&fake, &FakeClock::default());
        let job = seen.borrow().clone().unwrap();
        assert_eq!(job.name, JOB);
        assert_eq!(job.program, rig.program);
        assert_eq!(job.arguments, vec!["probe-mark", "--nonce", NONCE]);
        assert_eq!(job.description, DESCRIPTION);
    }

    #[test]
    fn a_mark_that_comes_late_is_seen_after_its_time() {
        let rig = Rig::new();
        let fake = FakeScheduler::default();
        let dir = rig.probe_dir.clone();
        let clock = FakeClock::with(move |t| {
            if t >= Duration::from_millis(2000) && !mark_file(&dir, NONCE).exists() {
                write_mark(&dir, NONCE, &|_| None, now()).unwrap();
            }
        });
        let report = rig.run(&fake, &clock);
        assert_eq!(line(&report, "mark"), "seen after 2.0 s, account unknown");
        assert_eq!(report.verdict, Verdict::Proven);
        cleaned_up(&rig, &fake);
    }

    #[test]
    fn a_mark_not_seen_is_not_proven_and_the_job_is_removed() {
        let rig = Rig::new();
        let fake = FakeScheduler::default();
        let clock = FakeClock::default();
        let report = rig.run(&fake, &clock);
        assert_eq!(line(&report, "mark"), "not seen in 60 s");
        assert_eq!(clock.now(), Duration::from_secs(60));
        // Everything else was there: the read-back and the protection were still looked at.
        assert_eq!(line(&report, "read_back.action"), "exact");
        assert_eq!(
            report.verdict,
            Verdict::NotProven("mark: not seen in 60 s".into())
        );
        assert_eq!(
            report.lines.last().unwrap(),
            "result=NOT PROVEN: mark: not seen in 60 s"
        );
        cleaned_up(&rig, &fake);
        // A mark file that is there but is not a mark of this nonce: not seen, and why.
        let rig = Rig::new();
        let mut fake = FakeScheduler::default();
        let dir = rig.probe_dir.clone();
        fake.on_run = Some(Box::new(move |_: &JobSpec| {
            std::fs::write(mark_file(&dir, NONCE), br#"{"nonce":"other"}"#).unwrap();
        }));
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(
            line(&report, "mark"),
            "not seen in 60 s (a mark file is there but does not read: it names another nonce)"
        );
        cleaned_up(&rig, &fake);
    }

    /// A mark path that cannot be read (here: a folder) is said — never taken for "no mark
    /// yet" — and a mark that cannot be removed is a clean-up failure, never "removed".
    #[test]
    fn a_mark_that_cannot_be_read_or_removed_is_said() {
        let rig = Rig::new();
        let mut fake = FakeScheduler::default();
        let dir = rig.probe_dir.clone();
        fake.on_run = Some(Box::new(move |_: &JobSpec| {
            std::fs::create_dir(mark_file(&dir, NONCE)).unwrap();
        }));
        let report = rig.run(&fake, &FakeClock::default());
        let mark = line(&report, "mark");
        assert!(
            mark.starts_with("not seen in 60 s (a mark file is there but does not read: "),
            "{mark}"
        );
        let removed = line(&report, "removed");
        let prefix = format!(
            "no: the mark {}: ",
            mark_file(&rig.probe_dir, NONCE).display()
        );
        assert!(removed.starts_with(&prefix), "{removed}");
        assert!(matches!(report.verdict, Verdict::NotProven(_)));
        assert!(
            fake.jobs.borrow().is_empty(),
            "the job is removed all the same"
        );
        assert!(matches!(
            read_mark(&mark_file(&rig.probe_dir, NONCE), NONCE),
            Some(Err(_))
        ));
    }

    #[test]
    fn a_create_that_fails_is_not_proven_and_nothing_else_is_reached() {
        let rig = Rig::new();
        let fake = FakeScheduler {
            fail_create: Some(SchedulerError::Exited {
                tool: "schtasks /Create".into(),
                code: Some(1),
                text: String::new(),
            }),
            ..FakeScheduler::default()
        };
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(
            line(&report, "created"),
            "no: schtasks /Create exited with code 1; creating a job that runs as the system \
             account needs an administrator prompt"
        );
        for key in [
            "run_now",
            "mark",
            "read_back.action",
            "read_back.account",
            "read_back.triggers",
            "read_back.enabled",
            "read_back.protection",
        ] {
            assert_eq!(line(&report, key), "not reached", "{key}");
        }
        assert_eq!(line(&report, "removed"), "yes");
        assert!(
            matches!(&report.verdict, Verdict::NotProven(w) if w.starts_with("created: no: schtasks /Create exited with code 1"))
        );
        // The clean-up looked for the job (there was none to delete).
        assert_eq!(
            calls(&fake),
            vec![
                Call::Exists(JOB.into()),
                Call::Create(JOB.into()),
                Call::Exists(JOB.into())
            ]
        );
        assert!(!rig.probe_dir.exists());
        // Another kind of failure: no administrator hint.
        let fake = FakeScheduler {
            fail_create: Some(SchedulerError::TimedOut {
                tool: "schtasks /Create".into(),
                seconds: 30,
            }),
            ..FakeScheduler::default()
        };
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(
            line(&report, "created"),
            "no: schtasks /Create did not finish in 30 s and was stopped"
        );
    }

    #[test]
    fn a_run_that_fails_is_not_proven_and_the_job_is_removed() {
        let rig = Rig::new();
        let fake = FakeScheduler {
            fail_run: Some(SchedulerError::Exited {
                tool: "schtasks /Run".into(),
                code: Some(1),
                text: String::new(),
            }),
            ..rig.marking(FakeScheduler::default())
        };
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(
            line(&report, "run_now"),
            "no: schtasks /Run exited with code 1"
        );
        assert_eq!(line(&report, "mark"), "not reached");
        assert_eq!(line(&report, "read_back.account"), "system");
        assert_eq!(
            report.verdict,
            Verdict::NotProven("run_now: no: schtasks /Run exited with code 1".into())
        );
        cleaned_up(&rig, &fake);
    }

    fn with_facts(rig: &Rig, edit: impl Fn(&mut JobFacts) + 'static) -> (Report, FakeScheduler) {
        let fake = FakeScheduler {
            edit_facts: Some(Box::new(edit)),
            ..rig.marking(FakeScheduler::default())
        };
        (rig.run(&fake, &FakeClock::default()), fake)
    }

    #[test]
    fn a_read_back_that_differs_is_not_proven_and_names_the_first_thing() {
        let rig = Rig::new();
        let (report, fake) = with_facts(&rig, |f| f.program = "%SystemRoot%\\x.exe".into());
        let action = line(&report, "read_back.action").to_string();
        assert!(
            action.starts_with("differs: the program is \"%SystemRoot%"),
            "{action}"
        );
        assert_eq!(
            report.verdict,
            Verdict::NotProven(format!("read_back.action: {action}"))
        );
        cleaned_up(&rig, &fake);

        let rig = Rig::new();
        let (report, fake) = with_facts(&rig, |f| f.user_id = Some("S-1-5-19".into()));
        assert_eq!(line(&report, "read_back.account"), "other: S-1-5-19");
        assert_eq!(
            report.verdict,
            Verdict::NotProven("read_back.account: other: S-1-5-19".into())
        );
        cleaned_up(&rig, &fake);

        let rig = Rig::new();
        let (report, fake) = with_facts(&rig, |f| f.boot_trigger = None);
        assert_eq!(
            line(&report, "read_back.triggers"),
            "missing: no boot trigger"
        );
        assert_eq!(
            report.verdict,
            Verdict::NotProven("read_back.triggers: missing: no boot trigger".into())
        );
        cleaned_up(&rig, &fake);

        let rig = Rig::new();
        let (report, fake) = with_facts(&rig, |f| {
            f.time_trigger.as_mut().unwrap().interval = Some("PT1H".into());
            f.boot_trigger.as_mut().unwrap().enabled = false;
        });
        assert_eq!(
            line(&report, "read_back.triggers"),
            "missing: the boot trigger is disabled; the time trigger repeats every PT1H, not PT15M"
        );
        cleaned_up(&rig, &fake);

        let rig = Rig::new();
        let (report, fake) = with_facts(&rig, |f| f.enabled = false);
        assert_eq!(line(&report, "read_back.enabled"), "no");
        assert_eq!(
            report.verdict,
            Verdict::NotProven("read_back.enabled: no".into())
        );
        cleaned_up(&rig, &fake);

        // Several: the first in the order of the lines.
        let rig = Rig::new();
        let (report, fake) = with_facts(&rig, |f| {
            f.enabled = false;
            f.user_id = None;
        });
        assert_eq!(
            report.verdict,
            Verdict::NotProven("read_back.account: other: none given".into())
        );
        cleaned_up(&rig, &fake);
    }

    #[test]
    fn a_read_back_that_fails_is_not_proven_and_the_job_is_still_removed() {
        let rig = Rig::new();
        let fake = FakeScheduler {
            fail_read_back: Some(SchedulerError::Unreadable {
                what: "the job's definition".into(),
                why: "not our job's shape: 2 Exec actions, one expected".into(),
            }),
            ..rig.marking(FakeScheduler::default())
        };
        let report = rig.run(&fake, &FakeClock::default());
        let not_read = "not read: the job's definition could not be read: not our job's shape: \
                        2 Exec actions, one expected";
        for key in [
            "read_back.action",
            "read_back.account",
            "read_back.triggers",
            "read_back.enabled",
        ] {
            assert_eq!(line(&report, key), not_read, "{key}");
        }
        assert_eq!(
            report.verdict,
            Verdict::NotProven(format!("read_back.action: {not_read}"))
        );
        cleaned_up(&rig, &fake);
    }

    fn with_protection(
        rig: &Rig,
        protection: Result<Protection, SchedulerError>,
    ) -> (Report, FakeScheduler) {
        let fake = FakeScheduler {
            protection,
            ..rig.marking(FakeScheduler::default())
        };
        (rig.run(&fake, &FakeClock::default()), fake)
    }

    #[test]
    fn protection_that_is_not_system_and_administrators_only_is_not_proven() {
        let rig = Rig::new();
        let (report, fake) = with_protection(
            &rig,
            Ok(Protection {
                owner: None,
                everybody: false,
                others: vec!["BU".into(), "S-1-5-21-1-2-3-1001".into()],
            }),
        );
        assert_eq!(
            line(&report, "read_back.protection"),
            "also changeable by: BU, S-1-5-21-1-2-3-1001"
        );
        assert_eq!(
            report.verdict,
            Verdict::NotProven(
                "read_back.protection: also changeable by: BU, S-1-5-21-1-2-3-1001".into()
            )
        );
        cleaned_up(&rig, &fake);

        let rig = Rig::new();
        let (report, fake) = with_protection(
            &rig,
            Ok(Protection {
                owner: Some("S-1-5-21-1-2-3-1001".into()),
                everybody: false,
                others: vec![],
            }),
        );
        assert_eq!(
            line(&report, "read_back.protection"),
            "owner: S-1-5-21-1-2-3-1001"
        );
        assert!(matches!(report.verdict, Verdict::NotProven(_)));
        cleaned_up(&rig, &fake);

        let rig = Rig::new();
        let (report, fake) = with_protection(
            &rig,
            Err(SchedulerError::Unreadable {
                what: "the job file's saved ACL".into(),
                why: "1 lines, not the file's name and its SDDL".into(),
            }),
        );
        assert_eq!(
            line(&report, "read_back.protection"),
            "not read: the job file's saved ACL could not be read: 1 lines, not the file's \
             name and its SDDL"
        );
        assert!(
            matches!(&report.verdict, Verdict::NotProven(w) if w.starts_with("read_back.protection: not read"))
        );
        cleaned_up(&rig, &fake);
    }

    /// icacls' saved ACL names no owner: protected, and the line says the owner was not checked.
    #[test]
    fn an_owner_not_read_is_said_and_not_judged() {
        let rig = Rig::new();
        let (report, fake) = with_protection(&rig, Ok(Protection::default()));
        assert_eq!(
            line(&report, "read_back.protection"),
            "system and administrators only (the owner is not in the saved ACL: not checked)"
        );
        assert_eq!(report.verdict, Verdict::Proven);
        cleaned_up(&rig, &fake);
    }

    #[test]
    fn a_clean_up_that_fails_is_its_own_line_and_not_proven() {
        let rig = Rig::new();
        let fake = FakeScheduler {
            fail_delete: Some(SchedulerError::Exited {
                tool: "schtasks /Delete".into(),
                code: Some(1),
                text: String::new(),
            }),
            ..rig.marking(FakeScheduler::default())
        };
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(
            line(&report, "removed"),
            "no: the job is still there: schtasks /Delete exited with code 1"
        );
        assert_eq!(
            report.verdict,
            Verdict::NotProven(
                "removed: no: the job is still there: schtasks /Delete exited with code 1".into()
            )
        );
        // The mark is removed all the same.
        assert!(!mark_file(&rig.probe_dir, NONCE).exists());
        // Not able to ask after the steps: deleted anyway, reported. (`exists` answers the
        // pre-check, and fails once a job is there.)
        let rig = Rig::new();
        let fake = rig.marking(FakeScheduler::default());
        struct FailingAfterCreate(FakeScheduler);
        impl Scheduler for FailingAfterCreate {
            fn create(&self, spec: &JobSpec) -> Result<(), SchedulerError> {
                self.0.create(spec)
            }
            fn run_now(&self, name: &str) -> Result<(), SchedulerError> {
                self.0.run_now(name)
            }
            fn read_back(&self, name: &str) -> Result<JobFacts, SchedulerError> {
                self.0.read_back(name)
            }
            fn protection(&self, name: &str) -> Result<Protection, SchedulerError> {
                self.0.protection(name)
            }
            fn delete(&self, name: &str) -> Result<(), SchedulerError> {
                self.0.delete(name)
            }
            fn exists(&self, name: &str) -> Result<bool, SchedulerError> {
                if self.0.jobs.borrow().is_empty() {
                    self.0.exists(name)
                } else {
                    Err(SchedulerError::TimedOut {
                        tool: "schtasks /Query".into(),
                        seconds: 30,
                    })
                }
            }
        }
        let failing = FailingAfterCreate(fake);
        let report = rig.run(&failing, &FakeClock::default());
        assert_eq!(
            line(&report, "removed"),
            "no: cannot tell whether the job is gone: schtasks /Query did not finish in 30 s and \
             was stopped"
        );
        assert!(failing.0.jobs.borrow().is_empty(), "deleted anyway");
        assert!(matches!(&report.verdict, Verdict::NotProven(w) if w.starts_with("removed: no")));
    }

    #[test]
    fn a_job_of_the_name_already_there_is_left_as_it_is() {
        let rig = Rig::new();
        let fake = FakeScheduler::default();
        let theirs = JobSpec {
            name: JOB.into(),
            program: rig.program.clone(),
            arguments: vec![],
            description: "theirs".into(),
        };
        fake.jobs.borrow_mut().insert(JOB.into(), theirs.clone());
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(
            line(&report, "created"),
            "no: a job named PrroUpdaterProbe-01234567 is already there (not this run's; left \
             as it is)"
        );
        assert_eq!(line(&report, "removed"), "yes: nothing was created");
        assert_eq!(calls(&fake), vec![Call::Exists(JOB.into())]);
        assert_eq!(fake.jobs.borrow().get(JOB), Some(&theirs));
        assert!(
            matches!(&report.verdict, Verdict::NotProven(w) if w.starts_with("created: no: a job named"))
        );
        // The scheduler cannot be asked: not proven, nothing made.
        let fake = FakeScheduler {
            fail_exists: Some(SchedulerError::NotStarted {
                tool: "schtasks /Query".into(),
                why: "gone".into(),
            }),
            ..FakeScheduler::default()
        };
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(
            line(&report, "created"),
            "no: cannot ask the scheduler whether PrroUpdaterProbe-01234567 is there: schtasks \
             /Query could not be started: gone"
        );
        assert_eq!(calls(&fake), vec![Call::Exists(JOB.into())]);
        assert!(!rig.probe_dir.exists());
    }

    #[test]
    fn an_unsupported_platform_is_said_and_nothing_is_touched() {
        let rig = Rig::new();
        let report = probe_scheduler(&Probe {
            scheduler: &Unsupported,
            clock: &FakeClock::default(),
            probe_dir: &rig.probe_dir,
            program: Some(rig.program.clone()),
            nonce: NONCE,
            wait: Duration::from_secs(60),
            platform: "linux",
            target: "x86_64-unknown-linux-gnu",
        });
        assert_eq!(
            report.lines,
            vec![
                "probe=scheduler",
                "platform=linux target=x86_64-unknown-linux-gnu",
                "job=PrroUpdaterProbe-01234567",
                "created=no: not supported on this platform yet",
                "run_now=not reached",
                "mark=not reached",
                "read_back.action=not reached",
                "read_back.account=not reached",
                "read_back.triggers=not reached",
                "read_back.enabled=not reached",
                "read_back.protection=not reached",
                "removed=yes: nothing was created",
                "result=NOT SUPPORTED on this platform yet",
            ]
        );
        assert_eq!(report.verdict, Verdict::NotSupported);
        assert!(!rig.probe_dir.exists(), "nothing made on disk");
        // A scheduler that answers whether a job is there but cannot create one: the same.
        let fake = FakeScheduler {
            fail_create: Some(SchedulerError::NotSupported { what: "create" }),
            ..FakeScheduler::default()
        };
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(report.verdict, Verdict::NotSupported);
        assert_eq!(
            line(&report, "created"),
            "no: not supported on this platform yet"
        );
        assert_eq!(line(&report, "removed"), "yes: nothing was created");
        assert_eq!(
            calls(&fake),
            vec![Call::Exists(JOB.into()), Call::Create(JOB.into())]
        );
        assert!(!rig.probe_dir.exists());
    }

    #[test]
    fn without_its_own_absolute_path_nothing_is_created() {
        let rig = Rig::new();
        let fake = FakeScheduler::default();
        for program in [None, Some(PathBuf::from("relative.exe"))] {
            let report = probe_scheduler(&Probe {
                scheduler: &fake,
                clock: &FakeClock::default(),
                probe_dir: &rig.probe_dir,
                program,
                nonce: NONCE,
                wait: Duration::from_secs(5),
                platform: "windows",
                target: TARGET,
            });
            assert_eq!(
                line(&report, "created"),
                "no: this program's own path is not known as an absolute path"
            );
            assert_eq!(line(&report, "removed"), "yes: nothing was created");
            assert!(matches!(report.verdict, Verdict::NotProven(_)));
        }
        assert!(!calls(&fake).iter().any(|c| matches!(c, Call::Create(_))));
        assert!(!rig.probe_dir.exists());
    }

    /// A probe folder that was already there stays; a file in it that is not this run's too.
    #[test]
    fn a_probe_folder_that_was_there_stays() {
        let rig = Rig::new();
        std::fs::create_dir_all(&rig.probe_dir).unwrap();
        std::fs::write(rig.probe_dir.join("other.txt"), b"x").unwrap();
        let fake = rig.marking(FakeScheduler::default());
        let report = rig.run(&fake, &FakeClock::default());
        assert_eq!(report.verdict, Verdict::Proven);
        assert!(rig.probe_dir.join("other.txt").exists());
        assert!(!mark_file(&rig.probe_dir, NONCE).exists());
    }

    #[test]
    fn a_mark_is_written_once_with_what_was_found() {
        let rig = Rig::new();
        std::fs::create_dir_all(&rig.probe_dir).unwrap();
        let path = write_mark(&rig.probe_dir, NONCE, &system_env, now()).unwrap();
        assert_eq!(path, rig.probe_dir.join(format!("mark-{NONCE}.json")));
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "nonce": NONCE, "pid": std::process::id(), "username": "PC$",
                "userdomain": "WORKGROUP", "time": "2026-12-19T10:00:00+00:00"
            })
        );
        let mark = read_mark(&path, NONCE).unwrap().unwrap();
        assert_eq!(mark.account(), "WORKGROUP\\PC$");
        assert_eq!(mark.pid, u64::from(std::process::id()));
        // Once: a second one is refused.
        assert!(write_mark(&rig.probe_dir, NONCE, &system_env, now()).is_err());
        // Nothing found: null, and the account unknown.
        let other = "f".repeat(32);
        let path = write_mark(&rig.probe_dir, &other, &|_| None, now()).unwrap();
        let mark = read_mark(&path, &other).unwrap().unwrap();
        assert_eq!((mark.username, mark.userdomain), (None, None));
        assert_eq!(
            Mark {
                nonce: other.clone(),
                pid: 1,
                username: Some("u".into()),
                userdomain: None,
                time: String::new()
            }
            .account(),
            "u"
        );
        // Read against another nonce: not this run's mark.
        assert_eq!(
            read_mark(&path, NONCE),
            Some(Err("it names another nonce".into()))
        );
        assert_eq!(read_mark(&rig.probe_dir.join("none.json"), NONCE), None);
        std::fs::write(&path, b"{").unwrap();
        assert!(matches!(read_mark(&path, &other), Some(Err(w)) if w.starts_with("not a mark")));
        // The folder must be there: it is the probe's, never made by the mark.
        let gone = rig.probe_dir.join("gone");
        assert!(write_mark(&gone, NONCE, &system_env, now()).is_err());
        assert!(!gone.exists());
    }

    #[test]
    fn a_nonce_is_32_lowercase_hex_and_nothing_else() {
        assert!(is_nonce(NONCE));
        for bad in [
            "",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789abcdef",
            "0123456789abcdef0123456789abc/de",
            "0123456789abcdef0123456789abc\\de",
            "..\\..\\..\\..\\..\\..\\..\\..\\x",
            "0123456789abcdef0123456789abcdeg",
            "0123456789abcdef 123456789abcdef",
        ] {
            assert!(!is_nonce(bad), "{bad:?}");
            assert!(write_mark(Path::new("/nonexistent"), bad, &|_| None, now())
                .unwrap_err()
                .ends_with("is not 32 lowercase hex digits"));
        }
        let a = fresh_nonce();
        let b = fresh_nonce();
        assert!(is_nonce(&a) && is_nonce(&b), "{a} {b}");
        assert_ne!(a, b);
        assert_eq!(job_name(&a), format!("PrroUpdaterProbe-{}", &a[..8]));
    }

    #[test]
    fn the_real_clock_moves_and_sleeps() {
        let clock = RealClock::started();
        let before = clock.now();
        clock.sleep(Duration::from_millis(20));
        assert!(clock.now() >= before + Duration::from_millis(20));
    }
}
