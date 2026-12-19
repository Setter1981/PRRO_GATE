//! The system's job scheduler, as the update service will use it (slice K3a): one seam,
//! [`Scheduler`], with Windows' implementation by its own tools ([`tools::ToolScheduler`]:
//! `schtasks.exe`, `icacls.exe`), an explicit "not supported on this platform yet" for every
//! other platform ([`Unsupported`]; systemd timers and launchd come with the first such site),
//! and a fake for the tests.
//!
//! Every job this program registers is the same kind of job: **the system account, at every
//! boot and every 15 minutes** ([`task_xml`]: the shape proven by hand on a Windows Vista SP2
//! PC, 2026-12-19). Only its name, its program, its arguments and its description vary
//! ([`JobSpec`]). What the scheduler holds is read back ([`parse_task_xml`] → [`JobFacts`]),
//! who may change it is read from its security descriptor ([`sddl::sddl_protection`] →
//! [`Protection`]), and [`judge`] lists what is missing — nothing missing = proven.
//!
//! Nothing here parses a Windows command's own (localized) text: decisions are taken on exit
//! codes, on the XML read back and on SDDL only.

pub mod sddl;
pub mod tools;
pub mod xml;

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

pub use sddl::{sddl_protection, Protection};

use crate::platform::Os;
use xml::Element;

/// The system account's SID (`S-1-5-18`): what a job is registered to run as, and what its
/// read-back must name. A SID, never an account name: the names differ with the language of
/// Windows.
pub const SYSTEM_SID: &str = "S-1-5-18";

/// How often the time trigger repeats.
pub const INTERVAL: &str = "PT15M";

/// The time trigger's start: fixed, in the past — a repeating job must not depend on the PC's
/// clock being right.
pub const START_BOUNDARY: &str = "2026-01-01T00:00:00";

/// The task schema's namespace.
pub const TASK_NAMESPACE: &str = "http://schemas.microsoft.com/windows/2004/02/mit/task";

/// A job to register: what varies between this program's jobs. The triggers, the account and
/// the settings are not parameters (see the module's documentation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSpec {
    /// `[A-Za-z0-9._-]{1,64}`, in the scheduler's root folder.
    pub name: String,
    /// The program, an absolute path.
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub description: String,
}

/// One trigger as read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    /// `Enabled` (absent: enabled, the schema's default).
    pub enabled: bool,
    /// `Repetition/Interval`.
    pub interval: Option<String>,
    /// `Repetition/Duration` (absent: repeats without end).
    pub duration: Option<String>,
    /// `EndBoundary` (absent: never ends).
    pub end_boundary: Option<String>,
}

/// What the scheduler holds for a job, as read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobFacts {
    /// The one `Exec` action's `Command`, as written there (quotes, variables and all).
    pub program: String,
    /// Its `Arguments` (empty when there are none).
    pub arguments: String,
    /// The principal's `UserId`, as text (judged by it, whatever `LogonType` says).
    pub user_id: Option<String>,
    pub boot_trigger: Option<Trigger>,
    pub time_trigger: Option<Trigger>,
    /// `Settings/Enabled` (absent: enabled).
    pub enabled: bool,
}

/// Why a scheduler call did not do what was asked. The text of a tool is kept for showing
/// only — never decided on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedulerError {
    /// This platform has no scheduler implementation yet.
    NotSupported { what: &'static str },
    /// The scheduler's tool could not be started.
    NotStarted { tool: String, why: String },
    /// It did not finish within its deadline, and was stopped.
    TimedOut { tool: String, seconds: u64 },
    /// It exited with a code other than the one that means done (`None`: no code, killed).
    Exited {
        tool: String,
        code: Option<i32>,
        /// What it printed, lossily decoded, on one line — for showing.
        text: String,
    },
    /// Its answer could not be read.
    Unreadable { what: String, why: String },
    /// A file of this program's own could not be written or removed.
    Local { what: String, why: String },
    /// The job was refused before anything was asked of the scheduler.
    Refused(String),
}

impl fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchedulerError::NotSupported { what } => {
                write!(f, "not supported on this platform yet ({what})")
            }
            SchedulerError::NotStarted { tool, why } => {
                write!(f, "{tool} could not be started: {why}")
            }
            SchedulerError::TimedOut { tool, seconds } => {
                write!(f, "{tool} did not finish in {seconds} s and was stopped")
            }
            SchedulerError::Exited { tool, code, text } => {
                match code {
                    Some(code) => write!(f, "{tool} exited with code {code}")?,
                    None => write!(f, "{tool} ended without an exit code")?,
                }
                if !text.is_empty() {
                    write!(f, " (it said: {text:?})")?;
                }
                Ok(())
            }
            SchedulerError::Unreadable { what, why } => {
                write!(f, "{what} could not be read: {why}")
            }
            SchedulerError::Local { what, why } => write!(f, "{what}: {why}"),
            SchedulerError::Refused(why) => write!(f, "refused: {why}"),
        }
    }
}

impl std::error::Error for SchedulerError {}

/// The system's job scheduler.
pub trait Scheduler {
    /// Register the job (replacing nothing: the caller has asked [`Scheduler::exists`] first).
    fn create(&self, spec: &JobSpec) -> Result<(), SchedulerError>;
    /// Ask the scheduler to run the job now.
    fn run_now(&self, name: &str) -> Result<(), SchedulerError>;
    /// What the scheduler holds for the job.
    fn read_back(&self, name: &str) -> Result<JobFacts, SchedulerError>;
    /// Who may change the job.
    fn protection(&self, name: &str) -> Result<Protection, SchedulerError>;
    /// Remove the job.
    fn delete(&self, name: &str) -> Result<(), SchedulerError>;
    /// Is there a job of this name?
    fn exists(&self, name: &str) -> Result<bool, SchedulerError>;
}

/// The scheduler of a platform this build has no implementation for: every call says so.
#[derive(Debug, Clone, Copy, Default)]
pub struct Unsupported;

impl Scheduler for Unsupported {
    fn create(&self, _: &JobSpec) -> Result<(), SchedulerError> {
        Err(SchedulerError::NotSupported { what: "create" })
    }
    fn run_now(&self, _: &str) -> Result<(), SchedulerError> {
        Err(SchedulerError::NotSupported { what: "run now" })
    }
    fn read_back(&self, _: &str) -> Result<JobFacts, SchedulerError> {
        Err(SchedulerError::NotSupported { what: "read back" })
    }
    fn protection(&self, _: &str) -> Result<Protection, SchedulerError> {
        Err(SchedulerError::NotSupported { what: "protection" })
    }
    fn delete(&self, _: &str) -> Result<(), SchedulerError> {
        Err(SchedulerError::NotSupported { what: "delete" })
    }
    fn exists(&self, _: &str) -> Result<bool, SchedulerError> {
        Err(SchedulerError::NotSupported { what: "exists" })
    }
}

/// The platform's scheduler: Windows' by its own tools, with its temporary files in
/// `work_dir`; elsewhere [`Unsupported`].
pub fn this_platform(
    os: Os,
    env: &dyn Fn(&str) -> Option<OsString>,
    work_dir: &Path,
) -> Box<dyn Scheduler> {
    match os {
        Os::Windows => Box::new(tools::ToolScheduler::windows(env, work_dir)),
        Os::Linux | Os::MacOs => Box::new(Unsupported),
    }
}

/// A job's name: `[A-Za-z0-9._-]{1,64}`, not only dots.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !name.chars().all(|c| c == '.');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "the job name {name:?} is not 1 to 64 of A-Z, a-z, 0-9, '.', '_' and '-'"
        ))
    }
}

fn check_text(what: &str, text: &str) -> Result<(), String> {
    match text.chars().find(|c| c.is_control()) {
        Some(c) => Err(format!("{what} holds the control character {c:?}")),
        None => Ok(()),
    }
}

/// One argument quoted so that Windows' command-line splitting (the C runtime's rules, which
/// Rust's own `std::env::args` follows) gives it back unchanged.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_string();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// The arguments as one command-line string, each quoted by [`quote_windows_arg`].
pub fn windows_command_line(args: &[String]) -> String {
    args.iter()
        .map(|a| quote_windows_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// The task definition of a job (task schema 1.2, the shape proven on Vista): the system account
/// by SID, a boot trigger, a time trigger repeating every 15 minutes from a fixed start in the
/// past, one `Exec` action. No `LogonType` is written (Vista adds one on its own; it is not
/// judged). Refuses a bad name, a program that is not an absolute path, a control character in
/// any text, and a `%` in the program or an argument (the scheduler would expand it: what runs
/// would not be what was registered).
pub fn task_xml(spec: &JobSpec) -> Result<String, String> {
    check_name(&spec.name)?;
    let program = spec
        .program
        .to_str()
        .ok_or_else(|| format!("the program {:?} is not valid Unicode", spec.program))?;
    if !spec.program.is_absolute() {
        return Err(format!("the program {program:?} is not an absolute path"));
    }
    check_text("the description", &spec.description)?;
    check_text("the program", program)?;
    if program.contains(['%', '"']) {
        return Err(format!("the program {program:?} holds a '%' or a '\"'"));
    }
    for arg in &spec.arguments {
        check_text("an argument", arg)?;
        if arg.contains('%') {
            return Err(format!("the argument {arg:?} holds a '%'"));
        }
    }
    let command = if program.contains(' ') {
        format!("\"{program}\"")
    } else {
        program.to_string()
    };
    let arguments = if spec.arguments.is_empty() {
        String::new()
    } else {
        format!(
            "      <Arguments>{}</Arguments>\r\n",
            escape(&windows_command_line(&spec.arguments))
        )
    };
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
<Task version=\"1.2\" xmlns=\"{TASK_NAMESPACE}\">\r\n\
\x20 <RegistrationInfo>\r\n\
\x20   <Description>{description}</Description>\r\n\
\x20 </RegistrationInfo>\r\n\
\x20 <Triggers>\r\n\
\x20   <BootTrigger>\r\n\
\x20     <Enabled>true</Enabled>\r\n\
\x20   </BootTrigger>\r\n\
\x20   <TimeTrigger>\r\n\
\x20     <Repetition>\r\n\
\x20       <Interval>{INTERVAL}</Interval>\r\n\
\x20       <StopAtDurationEnd>false</StopAtDurationEnd>\r\n\
\x20     </Repetition>\r\n\
\x20     <StartBoundary>{START_BOUNDARY}</StartBoundary>\r\n\
\x20     <Enabled>true</Enabled>\r\n\
\x20   </TimeTrigger>\r\n\
\x20 </Triggers>\r\n\
\x20 <Principals>\r\n\
\x20   <Principal id=\"Author\">\r\n\
\x20     <UserId>{SYSTEM_SID}</UserId>\r\n\
\x20     <RunLevel>HighestAvailable</RunLevel>\r\n\
\x20   </Principal>\r\n\
\x20 </Principals>\r\n\
\x20 <Settings>\r\n\
\x20   <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n\
\x20   <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n\
\x20   <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n\
\x20   <StartWhenAvailable>true</StartWhenAvailable>\r\n\
\x20   <Enabled>true</Enabled>\r\n\
\x20   <Hidden>false</Hidden>\r\n\
\x20   <ExecutionTimeLimit>PT5M</ExecutionTimeLimit>\r\n\
\x20 </Settings>\r\n\
\x20 <Actions Context=\"Author\">\r\n\
\x20   <Exec>\r\n\
\x20     <Command>{command}</Command>\r\n\
{arguments}\
\x20   </Exec>\r\n\
\x20 </Actions>\r\n\
</Task>\r\n",
        description = escape(&spec.description),
        command = escape(&command),
    ))
}

fn boolean(element: &Element) -> Result<bool, String> {
    match element.text.trim() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(format!("<{}> is {other:?}, not a boolean", element.name)),
    }
}

/// An element's `Enabled` child (absent: enabled).
fn enabled_of(element: &Element) -> Result<bool, String> {
    element.child("Enabled")?.map_or(Ok(true), boolean)
}

fn text_of(element: &Element, name: &str) -> Result<Option<String>, String> {
    Ok(element.child(name)?.map(|e| e.text.trim().to_string()))
}

fn trigger(element: &Element) -> Result<Trigger, String> {
    let repetition = element.child("Repetition")?;
    Ok(Trigger {
        enabled: enabled_of(element)?,
        interval: repetition
            .map(|r| text_of(r, "Interval"))
            .transpose()?
            .flatten(),
        duration: repetition
            .map(|r| text_of(r, "Duration"))
            .transpose()?
            .flatten(),
        end_boundary: text_of(element, "EndBoundary")?,
    })
}

/// Read a task definition as the scheduler answers it. Tolerant of what does not matter: the
/// encoding the declaration names (the text is already decoded), a byte-order mark, CRLF,
/// elements and attributes it does not know, namespace prefixes or none. Strict about what it
/// reads: an element found twice where once is expected is an error, and there must be exactly
/// one action, an `Exec` ("not our job's shape" otherwise).
pub fn parse_task_xml(text: &str) -> Result<JobFacts, String> {
    let root = xml::parse(text)?;
    if root.name != "Task" {
        return Err(format!("the root element is <{}>, not <Task>", root.name));
    }
    let actions = root
        .child("Actions")?
        .ok_or_else(|| "not our job's shape: no <Actions>".to_string())?;
    let mut execs = Vec::new();
    for action in &actions.children {
        match action.name.as_str() {
            "Exec" => execs.push(action),
            "ComHandler" | "SendEmail" | "ShowMessage" => {
                return Err(format!("not our job's shape: a <{}> action", action.name))
            }
            _ => {}
        }
    }
    let [exec] = execs[..] else {
        return Err(format!(
            "not our job's shape: {} Exec actions, one expected",
            execs.len()
        ));
    };
    let program = text_of(exec, "Command")?
        .ok_or_else(|| "not our job's shape: the Exec action has no <Command>".to_string())?;
    let arguments = exec
        .child("Arguments")?
        .map(|a| a.text.clone())
        .unwrap_or_default();
    let user_id = match root.child("Principals")? {
        None => None,
        Some(principals) => {
            let all: Vec<&Element> = principals
                .children
                .iter()
                .filter(|p| p.name == "Principal")
                .collect();
            match all[..] {
                [] => None,
                [one] => text_of(one, "UserId")?,
                _ => {
                    return Err(format!(
                        "not our job's shape: {} principals, one expected",
                        all.len()
                    ))
                }
            }
        }
    };
    let (boot_trigger, time_trigger) = match root.child("Triggers")? {
        None => (None, None),
        Some(triggers) => (
            triggers.child("BootTrigger")?.map(trigger).transpose()?,
            triggers.child("TimeTrigger")?.map(trigger).transpose()?,
        ),
    };
    let enabled = match root.child("Settings")? {
        None => true,
        Some(settings) => enabled_of(settings)?,
    };
    Ok(JobFacts {
        program,
        arguments,
        user_id,
        boot_trigger,
        time_trigger,
        enabled,
    })
}

/// One thing the read-back verdict found missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missing {
    /// The action is not exactly the registered program and arguments.
    Action(String),
    /// The job does not run as the system account (the `UserId` found, if any).
    Account(Option<String>),
    /// No enabled, unending boot trigger.
    BootTrigger(String),
    /// No enabled, unending time trigger repeating every 15 minutes.
    TimeTrigger(String),
    /// The job itself is disabled.
    Disabled,
    /// Its owner is neither the system account nor the administrators.
    Owner(String),
    /// Other accounts may change it.
    Writers(Vec<String>),
}

impl Missing {
    /// The short text of the probe's line.
    pub fn text(&self) -> String {
        match self {
            Missing::Action(what) => format!("differs: {what}"),
            Missing::Account(Some(user)) => format!("other: {user}"),
            Missing::Account(None) => "other: none given".into(),
            Missing::BootTrigger(what) | Missing::TimeTrigger(what) => what.clone(),
            Missing::Disabled => "no".into(),
            Missing::Owner(owner) => format!("owner: {owner}"),
            Missing::Writers(who) => format!("also changeable by: {}", who.join(", ")),
        }
    }
}

/// One character compared as Windows compares file names: by its simple upper-case form.
fn fold(c: char) -> char {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// Is the program read back the one registered? Case-insensitive, after trimming one pair of
/// surrounding quotes; a path that still holds a `%` (an unexpanded variable) is never equal to
/// the absolute path that was registered.
pub fn same_program(registered: &Path, found: &str) -> bool {
    let found = found.trim();
    let found = found
        .strip_prefix('"')
        .and_then(|f| f.strip_suffix('"'))
        .unwrap_or(found);
    let Some(registered) = registered.to_str() else {
        return false;
    };
    !found.contains('%')
        && registered.chars().count() == found.chars().count()
        && registered
            .chars()
            .zip(found.chars())
            .all(|(a, b)| fold(a) == fold(b))
}

/// The verdict on what was read back for the job: the action exactly the registered one, the
/// system account, an enabled boot trigger, an enabled time trigger repeating every 15 minutes
/// without end, the job enabled. Empty = all there.
pub fn judge_job(spec: &JobSpec, facts: &JobFacts) -> Vec<Missing> {
    let mut missing = Vec::new();
    let mut action = Vec::new();
    if !same_program(&spec.program, &facts.program) {
        action.push(format!(
            "the program is {:?}, not {:?}",
            facts.program,
            spec.program.display().to_string()
        ));
    }
    let arguments = windows_command_line(&spec.arguments);
    if facts.arguments != arguments {
        action.push(format!(
            "the arguments are {:?}, not {arguments:?}",
            facts.arguments
        ));
    }
    if !action.is_empty() {
        missing.push(Missing::Action(action.join("; ")));
    }
    let system = facts
        .user_id
        .as_deref()
        .is_some_and(|u| u.eq_ignore_ascii_case(SYSTEM_SID));
    if !system {
        missing.push(Missing::Account(facts.user_id.clone()));
    }
    match &facts.boot_trigger {
        None => missing.push(Missing::BootTrigger("no boot trigger".into())),
        Some(t) if !t.enabled => {
            missing.push(Missing::BootTrigger("the boot trigger is disabled".into()))
        }
        Some(Trigger {
            end_boundary: Some(end),
            ..
        }) => missing.push(Missing::BootTrigger(format!(
            "the boot trigger ends at {end}"
        ))),
        Some(_) => {}
    }
    let time = match &facts.time_trigger {
        None => Some("no time trigger".to_string()),
        Some(t) if !t.enabled => Some("the time trigger is disabled".into()),
        Some(t) => match (&t.interval, &t.duration, &t.end_boundary) {
            (None, _, _) => Some("the time trigger does not repeat".into()),
            (Some(i), _, _) if i != INTERVAL => Some(format!(
                "the time trigger repeats every {i}, not {INTERVAL}"
            )),
            (_, Some(d), _) if !d.is_empty() => Some(format!("the repetition stops after {d}")),
            (_, _, Some(end)) => Some(format!("the time trigger ends at {end}")),
            _ => None,
        },
    };
    if let Some(time) = time {
        missing.push(Missing::TimeTrigger(time));
    }
    if !facts.enabled {
        missing.push(Missing::Disabled);
    }
    missing
}

/// The verdict on who may change the job: system and administrators only. An owner the
/// security descriptor does not name (`icacls /save` saves the DACL only) is not judged — the
/// probe's line says so.
pub fn judge_protection(protection: &Protection) -> Vec<Missing> {
    let mut missing = Vec::new();
    if let Some(owner) = &protection.owner {
        if !sddl::is_system_or_administrators(owner) {
            missing.push(Missing::Owner(owner.clone()));
        }
    }
    let mut writers = Vec::new();
    if protection.everybody {
        writers.push("everybody (no DACL)".to_string());
    }
    writers.extend(protection.others.iter().cloned());
    if !writers.is_empty() {
        missing.push(Missing::Writers(writers));
    }
    missing
}

/// The whole read-back verdict: [`judge_job`] then [`judge_protection`]. Empty = proven.
pub fn judge(spec: &JobSpec, facts: &JobFacts, protection: &Protection) -> Vec<Missing> {
    let mut missing = judge_job(spec, facts);
    missing.extend(judge_protection(protection));
    missing
}

/// A scriptable scheduler for the tests: it keeps the jobs registered in memory, answers the
/// read-back with what [`task_xml`] wrote for the job (as [`parse_task_xml`] reads it), records
/// every call in order, and fails any call it is told to.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// One call, with the job's name.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Call {
        Create(String),
        RunNow(String),
        ReadBack(String),
        Protection(String),
        Delete(String),
        Exists(String),
    }

    type OnRun = Box<dyn Fn(&JobSpec)>;
    type EditFacts = Box<dyn Fn(&mut JobFacts)>;

    pub struct FakeScheduler {
        pub calls: RefCell<Vec<Call>>,
        pub jobs: RefCell<BTreeMap<String, JobSpec>>,
        pub fail_create: Option<SchedulerError>,
        pub fail_run: Option<SchedulerError>,
        pub fail_read_back: Option<SchedulerError>,
        pub fail_delete: Option<SchedulerError>,
        pub fail_exists: Option<SchedulerError>,
        /// Changes what is read back (after [`task_xml`] → [`parse_task_xml`]).
        pub edit_facts: Option<EditFacts>,
        pub protection: Result<Protection, SchedulerError>,
        /// What the job does when it is run.
        pub on_run: Option<OnRun>,
    }

    impl Default for FakeScheduler {
        fn default() -> Self {
            FakeScheduler {
                calls: RefCell::new(Vec::new()),
                jobs: RefCell::new(BTreeMap::new()),
                fail_create: None,
                fail_run: None,
                fail_read_back: None,
                fail_delete: None,
                fail_exists: None,
                edit_facts: None,
                protection: Ok(Protection {
                    owner: Some("BA".into()),
                    everybody: false,
                    others: Vec::new(),
                }),
                on_run: None,
            }
        }
    }

    impl FakeScheduler {
        fn call(&self, call: Call) {
            self.calls.borrow_mut().push(call);
        }

        fn job(&self, name: &str) -> Result<JobSpec, SchedulerError> {
            self.jobs
                .borrow()
                .get(name)
                .cloned()
                .ok_or_else(|| SchedulerError::Exited {
                    tool: "fake".into(),
                    code: Some(1),
                    text: format!("no job {name}"),
                })
        }
    }

    impl Scheduler for FakeScheduler {
        fn create(&self, spec: &JobSpec) -> Result<(), SchedulerError> {
            self.call(Call::Create(spec.name.clone()));
            if let Some(e) = &self.fail_create {
                return Err(e.clone());
            }
            task_xml(spec).map_err(SchedulerError::Refused)?;
            self.jobs
                .borrow_mut()
                .insert(spec.name.clone(), spec.clone());
            Ok(())
        }
        fn run_now(&self, name: &str) -> Result<(), SchedulerError> {
            self.call(Call::RunNow(name.into()));
            if let Some(e) = &self.fail_run {
                return Err(e.clone());
            }
            let job = self.job(name)?;
            if let Some(on_run) = &self.on_run {
                on_run(&job);
            }
            Ok(())
        }
        fn read_back(&self, name: &str) -> Result<JobFacts, SchedulerError> {
            self.call(Call::ReadBack(name.into()));
            if let Some(e) = &self.fail_read_back {
                return Err(e.clone());
            }
            let job = self.job(name)?;
            let mut facts = parse_task_xml(&task_xml(&job).unwrap()).unwrap();
            if let Some(edit) = &self.edit_facts {
                edit(&mut facts);
            }
            Ok(facts)
        }
        fn protection(&self, name: &str) -> Result<Protection, SchedulerError> {
            self.call(Call::Protection(name.into()));
            self.protection.clone()
        }
        fn delete(&self, name: &str) -> Result<(), SchedulerError> {
            self.call(Call::Delete(name.into()));
            if let Some(e) = &self.fail_delete {
                return Err(e.clone());
            }
            self.jobs.borrow_mut().remove(name);
            Ok(())
        }
        fn exists(&self, name: &str) -> Result<bool, SchedulerError> {
            self.call(Call::Exists(name.into()));
            if let Some(e) = &self.fail_exists {
                return Err(e.clone());
            }
            Ok(self.jobs.borrow().contains_key(name))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The Vista PC's own answer to `schtasks /Query /TN <name> /XML` for the job of the hand
    /// probe (2026-12-19): an `encoding="UTF-16"` header over bytes that are not, and a
    /// `LogonType` Vista added by itself.
    pub(crate) const VISTA_READBACK: &str = include_str!("../../testdata/vista-readback.xml");

    /// An absolute path on the platform the tests run on.
    pub(crate) fn abs(path: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:\\{}", path.replace('/', "\\")))
        } else {
            PathBuf::from(format!("/{path}"))
        }
    }

    pub(crate) fn spec() -> JobSpec {
        JobSpec {
            name: "PrroUpdaterProbe-0123abcd".into(),
            program: abs("Prro/updater/prro-updater.exe"),
            arguments: vec!["probe-mark".into(), "--nonce".into(), "0123abcd".repeat(4)],
            description: "a probe".into(),
        }
    }

    fn protected() -> Protection {
        Protection {
            owner: Some("SY".into()),
            everybody: false,
            others: vec![],
        }
    }

    /// Windows' command-line splitting (the C runtime's rules, as `std::env::args` follows
    /// them): the reference the quoting is checked against.
    fn split_windows(line: &str) -> Vec<String> {
        let chars: Vec<char> = line.chars().collect();
        let (mut args, mut current, mut in_arg, mut quoted) =
            (Vec::new(), String::new(), false, false);
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                let start = i;
                while i < chars.len() && chars[i] == '\\' {
                    i += 1;
                }
                let n = i - start;
                in_arg = true;
                if i < chars.len() && chars[i] == '"' {
                    current.push_str(&"\\".repeat(n / 2));
                    if n % 2 == 1 {
                        current.push('"');
                        i += 1;
                    }
                } else {
                    current.push_str(&"\\".repeat(n));
                }
                continue;
            }
            if c == '"' {
                in_arg = true;
                if quoted && chars.get(i + 1) == Some(&'"') {
                    current.push('"');
                    i += 2;
                    continue;
                }
                quoted = !quoted;
            } else if (c == ' ' || c == '\t') && !quoted {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            } else {
                in_arg = true;
                current.push(c);
            }
            i += 1;
        }
        if in_arg {
            args.push(current);
        }
        args
    }

    #[test]
    fn arguments_survive_windows_command_line_splitting() {
        let cases: Vec<Vec<&str>> = vec![
            vec!["probe-mark", "--nonce", "0123abcd"],
            vec!["a b", "c"],
            vec!["say \"hi\"", "x"],
            vec!["trailing\\", "next"],
            vec!["trailing two\\\\", "next"],
            vec!["C:\\Program Files\\x\\", "y"],
            vec!["\\\"", "\\\\\"", "\""],
            vec!["", "empty before"],
            vec!["a\\\\b", "no\\quote"],
            vec!["\"", "\"\"", " "],
        ];
        for case in cases {
            let args: Vec<String> = case.iter().map(|s| s.to_string()).collect();
            let line = windows_command_line(&args);
            assert_eq!(split_windows(&line), args, "{line}");
        }
        // Plain arguments are left as they are; backslashes alone are not doubled.
        assert_eq!(quote_windows_arg("C:\\x\\y"), "C:\\x\\y");
        assert_eq!(quote_windows_arg("a b\\"), "\"a b\\\\\"");
        assert_eq!(quote_windows_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_windows_arg(""), "\"\"");
    }

    /// The task definition, exactly: the proven shape, the order of its elements, no
    /// `LogonType`.
    #[test]
    fn the_task_definition_is_the_proven_shape() {
        let mut job = spec();
        job.program = abs("P F/x.exe");
        job.description = "a <probe> & 'more' \"quoted\"".into();
        job.arguments = vec!["probe-mark".into(), "a b".into()];
        let xml = task_xml(&job).unwrap();
        let program = abs("P F/x.exe").display().to_string();
        let expected = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n  \
<RegistrationInfo>\r\n    <Description>a &lt;probe&gt; &amp; &apos;more&apos; &quot;quoted&quot;</Description>\r\n  </RegistrationInfo>\r\n  \
<Triggers>\r\n    <BootTrigger>\r\n      <Enabled>true</Enabled>\r\n    </BootTrigger>\r\n    \
<TimeTrigger>\r\n      <Repetition>\r\n        <Interval>PT15M</Interval>\r\n        \
<StopAtDurationEnd>false</StopAtDurationEnd>\r\n      </Repetition>\r\n      \
<StartBoundary>2026-01-01T00:00:00</StartBoundary>\r\n      <Enabled>true</Enabled>\r\n    \
</TimeTrigger>\r\n  </Triggers>\r\n  \
<Principals>\r\n    <Principal id=\"Author\">\r\n      <UserId>S-1-5-18</UserId>\r\n      \
<RunLevel>HighestAvailable</RunLevel>\r\n    </Principal>\r\n  </Principals>\r\n  \
<Settings>\r\n    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n    \
<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n    \
<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n    \
<StartWhenAvailable>true</StartWhenAvailable>\r\n    <Enabled>true</Enabled>\r\n    \
<Hidden>false</Hidden>\r\n    <ExecutionTimeLimit>PT5M</ExecutionTimeLimit>\r\n  </Settings>\r\n  \
<Actions Context=\"Author\">\r\n    <Exec>\r\n      <Command>&quot;{program}&quot;</Command>\r\n      \
<Arguments>probe-mark &quot;a b&quot;</Arguments>\r\n    </Exec>\r\n  </Actions>\r\n</Task>\r\n"
        );
        assert_eq!(xml, expected);
        assert!(!xml.contains("LogonType"));
        // No arguments: no Arguments element.
        job.arguments.clear();
        assert!(!task_xml(&job).unwrap().contains("Arguments"));
    }

    /// What is written reads back as what was meant, and the verdict on it is empty.
    #[test]
    fn the_task_definition_reads_back_and_is_judged_proven() {
        let job = spec();
        let facts = parse_task_xml(&task_xml(&job).unwrap()).unwrap();
        assert_eq!(facts.program, job.program.display().to_string());
        assert_eq!(
            facts.arguments,
            format!("probe-mark --nonce {}", "0123abcd".repeat(4))
        );
        assert_eq!(facts.user_id.as_deref(), Some(SYSTEM_SID));
        let every_15 = Trigger {
            enabled: true,
            interval: Some("PT15M".into()),
            duration: None,
            end_boundary: None,
        };
        assert_eq!(facts.time_trigger, Some(every_15));
        assert_eq!(
            facts.boot_trigger,
            Some(Trigger {
                enabled: true,
                interval: None,
                duration: None,
                end_boundary: None
            })
        );
        assert!(facts.enabled);
        assert_eq!(judge(&job, &facts, &protected()), vec![]);
    }

    type SpecEdit = Box<dyn Fn(&mut JobSpec)>;
    fn spec_edit(f: impl Fn(&mut JobSpec) + 'static) -> SpecEdit {
        Box::new(f)
    }

    type FactsEdit = Box<dyn Fn(&mut JobFacts)>;
    fn facts_edit(f: impl Fn(&mut JobFacts) + 'static) -> FactsEdit {
        Box::new(f)
    }

    #[test]
    fn a_job_that_cannot_be_registered_exactly_is_refused() {
        let ok = spec();
        for (edit, why) in [
            (spec_edit(|j| j.name = String::new()), "the job name \"\""),
            (
                spec_edit(|j| j.name = "a\\b".into()),
                "the job name \"a\\\\b\"",
            ),
            (spec_edit(|j| j.name = "a b".into()), "the job name"),
            (spec_edit(|j| j.name = "x".repeat(65)), "the job name"),
            (spec_edit(|j| j.name = "..".into()), "the job name"),
            (
                spec_edit(|j| j.program = PathBuf::from("relative.exe")),
                "the program \"relative.exe\" is not an absolute path",
            ),
            (
                spec_edit(|j| j.description = "line\nbreak".into()),
                "the description holds the control character '\\n'",
            ),
            (
                spec_edit(|j| j.arguments.push("tab\there".into())),
                "an argument holds the control character '\\t'",
            ),
            (
                spec_edit(|j| j.program = abs("a\u{7}b.exe")),
                "the program holds the control character",
            ),
            (
                spec_edit(|j| j.program = abs("%TEMP%/x.exe")),
                "the program",
            ),
            (
                spec_edit(|j| j.arguments.push("%PATH%".into())),
                "the argument \"%PATH%\" holds a '%'",
            ),
        ] {
            let mut job = ok.clone();
            edit(&mut job);
            let got = task_xml(&job).unwrap_err();
            assert!(got.starts_with(why), "{got}");
        }
        let mut job = ok.clone();
        job.program = abs("%TEMP%/x.exe");
        assert!(task_xml(&job)
            .unwrap_err()
            .ends_with("holds a '%' or a '\"'"));
        for name in ["a", "A.b_c-9", &"x".repeat(64), ".a"] {
            let mut job = ok.clone();
            job.name = name.to_string();
            assert!(task_xml(&job).is_ok(), "{name}");
        }
    }

    /// The Vista PC's answer: the header that lies about the encoding, the `LogonType` Vista
    /// added — read, and the account judged by `UserId`.
    #[test]
    fn the_vista_answer_reads() {
        let facts = parse_task_xml(VISTA_READBACK).unwrap();
        assert_eq!(facts.program, "%SystemRoot%\\System32\\cmd.exe");
        assert_eq!(facts.arguments, "/c %ProgramData%\\PrroProbe\\mark.cmd job");
        assert_eq!(facts.user_id.as_deref(), Some("S-1-5-18"));
        assert!(facts.boot_trigger.as_ref().unwrap().enabled);
        let time = facts.time_trigger.as_ref().unwrap();
        assert!(time.enabled);
        assert_eq!(time.interval.as_deref(), Some("PT15M"));
        assert!(facts.enabled);
        // Judged against the job the hand probe registered: everything but the program, which
        // came back with its variable unexpanded — never equal to an absolute path.
        let job = JobSpec {
            name: "PrroProbe".into(),
            program: abs("Windows/System32/cmd.exe"),
            arguments: vec![
                "/c".into(),
                "%ProgramData%\\PrroProbe\\mark.cmd".into(),
                "job".into(),
            ],
            description: String::new(),
        };
        let missing = judge_job(&job, &facts);
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(
            matches!(&missing[0], Missing::Action(w) if w.starts_with("the program is \"%SystemRoot%"))
        );
        // With CRLF, a UTF-8 byte-order mark's character, the UTF-16 one: the same.
        let crlf = VISTA_READBACK.replace("\r\n", "\n").replace('\n', "\r\n");
        assert_eq!(parse_task_xml(&crlf).unwrap(), facts);
        assert_eq!(
            parse_task_xml(&format!("\u{feff}{VISTA_READBACK}")).unwrap(),
            facts
        );
    }

    #[test]
    fn unknown_elements_and_prefixes_do_not_matter() {
        let xml = task_xml(&spec()).unwrap();
        let extra = xml
            .replace(
                "<Settings>",
                "<Settings><Priority>7</Priority><IdleSettings><StopOnIdleEnd>true</StopOnIdleEnd></IdleSettings>",
            )
            .replace("<Triggers>", "<Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger>")
            .replace("<UserId>", "<LogonType>Password</LogonType><UserId>")
            .replace("<Exec>", "<Exec x=\"1\"><WorkingDirectory>C:\\</WorkingDirectory>");
        let facts = parse_task_xml(&extra).unwrap();
        assert_eq!(judge(&spec(), &facts, &protected()), vec![]);
        let prefixed = xml
            .replace("<", "<t:")
            .replace("<t:/", "</t:")
            .replace("<t:?", "<?");
        let prefixed = prefixed.replace("xmlns=", "xmlns:t=");
        assert_eq!(
            parse_task_xml(&prefixed).unwrap(),
            parse_task_xml(&xml).unwrap()
        );
    }

    /// `Enabled` is read as the schema's boolean (`true`/`false`/`1`/`0`), absent = enabled;
    /// no principal, or no `Principals`, is no account.
    #[test]
    fn enabled_and_the_principal_are_read_as_written() {
        let xml = task_xml(&spec()).unwrap();
        let boot = "<Enabled>true</Enabled>\r\n    </BootTrigger>";
        for (value, enabled) in [
            ("false", false),
            ("0", false),
            ("1", true),
            (" true ", true),
        ] {
            let changed = xml.replace(boot, &format!("<Enabled>{value}</Enabled></BootTrigger>"));
            let facts = parse_task_xml(&changed).unwrap();
            assert_eq!(facts.boot_trigger.unwrap().enabled, enabled, "{value:?}");
        }
        let settings = "<Enabled>true</Enabled>\r\n    <Hidden>";
        let disabled = xml.replace(settings, "<Enabled>false</Enabled><Hidden>");
        assert!(!parse_task_xml(&disabled).unwrap().enabled);
        let absent = xml.replace(settings, "<Hidden>");
        assert!(parse_task_xml(&absent).unwrap().enabled);
        let start = xml.find("<Principals>").unwrap();
        let end = xml.find("</Principals>").unwrap() + "</Principals>".len();
        for principals in ["<Principals></Principals>", ""] {
            let changed = format!("{}{principals}{}", &xml[..start], &xml[end..]);
            assert_eq!(
                parse_task_xml(&changed).unwrap().user_id,
                None,
                "{principals:?}"
            );
        }
        let no_triggers = {
            let start = xml.find("<Triggers>").unwrap();
            let end = xml.find("</Triggers>").unwrap() + "</Triggers>".len();
            format!("{}{}", &xml[..start], &xml[end..])
        };
        let facts = parse_task_xml(&no_triggers).unwrap();
        assert_eq!((facts.boot_trigger, facts.time_trigger), (None, None));
    }

    #[test]
    fn a_definition_that_is_not_our_jobs_shape_is_an_error() {
        let xml = task_xml(&spec()).unwrap();
        let exec = "<Exec><Command>C:\\other.exe</Command></Exec>";
        for (changed, why) in [
            (xml.replace("</Exec>", &format!("</Exec>{exec}")), "not our job's shape: 2 Exec actions"),
            (
                xml.replace("<Actions Context=\"Author\">", "<Actions><ComHandler><ClassId>x</ClassId></ComHandler>"),
                "not our job's shape: a <ComHandler> action",
            ),
            (
                {
                    let start = xml.find("<Exec>").unwrap();
                    let end = xml.find("</Exec>").unwrap() + "</Exec>".len();
                    format!("{}{}", &xml[..start], &xml[end..])
                },
                "not our job's shape: 0 Exec actions",
            ),
            (
                xml.replace("<Principal id=\"Author\">", "<Principal id=\"Other\"><UserId>S-1-5-19</UserId></Principal><Principal id=\"Author\">"),
                "not our job's shape: 2 principals",
            ),
            (xml.replace("<Interval>PT15M</Interval>", "<Interval>PT15M</Interval><Interval>PT1H</Interval>"), "<Repetition> has more than one <Interval>"),
            (xml.replace("</TimeTrigger>", "</TimeTrigger><TimeTrigger></TimeTrigger>"), "<Triggers> has more than one <TimeTrigger>"),
            (xml.replace("</BootTrigger>", "</BootTrigger><BootTrigger/>"), "<Triggers> has more than one <BootTrigger>"),
            (xml.replace("<UserId>S-1-5-18</UserId>", "<UserId>S-1-5-18</UserId><UserId>S-1-5-19</UserId>"), "<Principal> has more than one <UserId>"),
            (xml.replace("<Command>", "<Command>x</Command><Command>"), "<Exec> has more than one <Command>"),
            (xml.replace("<Hidden>false</Hidden>", "<Enabled>true</Enabled>"), "<Settings> has more than one <Enabled>"),
            (xml.replace("<Enabled>true</Enabled>\r\n    </BootTrigger>", "<Enabled>yes</Enabled></BootTrigger>"), "<Enabled> is \"yes\", not a boolean"),
            (xml.replace("Task", "Job"), "the root element is <Job>"),
            (xml.replace("<Actions Context=\"Author\">", "<Other>").replace("</Actions>", "</Other>"), "not our job's shape: no <Actions>"),
            (xml.replace("</Task>", ""), "<Task> is not closed"),
        ] {
            let got = parse_task_xml(&changed).unwrap_err();
            assert!(got.starts_with(why), "{why}: {got}");
        }
        let no_command = xml.replace(
            &format!("<Command>{}</Command>", spec().program.display()),
            "",
        );
        assert!(parse_task_xml(&no_command)
            .unwrap_err()
            .starts_with("not our job's shape: the Exec action has no <Command>"));
    }

    fn facts() -> JobFacts {
        parse_task_xml(&task_xml(&spec()).unwrap()).unwrap()
    }

    #[test]
    fn the_program_compares_without_case_and_quotes_the_arguments_exactly() {
        let job = spec();
        let program = job.program.display().to_string();
        for found in [
            program.to_uppercase(),
            program.to_lowercase(),
            format!("\"{program}\""),
            format!("  {program} "),
        ] {
            let mut f = facts();
            f.program = found.clone();
            assert_eq!(judge_job(&job, &f), vec![], "{found}");
        }
        for found in [
            format!("{program}x"),
            format!("\"{program}"),
            format!("%SystemDrive%{program}"),
            String::new(),
        ] {
            let mut f = facts();
            f.program = found.clone();
            assert!(
                matches!(&judge_job(&job, &f)[..], [Missing::Action(w)] if w.starts_with("the program is")),
                "{found}"
            );
        }
        for found in [
            format!("probe-mark --nonce {}", "0123ABCD".repeat(4)),
            format!("probe-mark  --nonce {}", "0123abcd".repeat(4)),
            format!("probe-mark --nonce {} ", "0123abcd".repeat(4)),
            "probe-mark".to_string(),
            String::new(),
        ] {
            let mut f = facts();
            f.arguments = found.clone();
            assert!(
                matches!(&judge_job(&job, &f)[..], [Missing::Action(w)] if w.starts_with("the arguments are")),
                "{found:?}"
            );
        }
        // A non-ASCII path compares by its simple upper-case form.
        assert!(same_program(
            &abs("Каса/Prro.exe"),
            &abs("КАСА/prro.EXE").display().to_string()
        ));
        assert!(!same_program(
            &abs("Каса/Prro.exe"),
            &abs("Касо/prro.exe").display().to_string()
        ));
    }

    #[test]
    fn the_account_is_judged_by_the_user_id_only() {
        let job = spec();
        for user in ["S-1-5-18", "s-1-5-18"] {
            let mut f = facts();
            f.user_id = Some(user.into());
            assert_eq!(judge_job(&job, &f), vec![], "{user}");
        }
        for user in [Some("S-1-5-19"), Some("SYSTEM"), Some("S-1-5-180"), None] {
            let mut f = facts();
            f.user_id = user.map(str::to_string);
            assert_eq!(
                judge_job(&job, &f),
                vec![Missing::Account(user.map(str::to_string))]
            );
        }
        assert_eq!(Missing::Account(None).text(), "other: none given");
        assert_eq!(
            Missing::Account(Some("S-1-5-19".into())).text(),
            "other: S-1-5-19"
        );
    }

    #[test]
    fn both_triggers_must_be_there_enabled_and_unending() {
        let job = spec();
        let cases: Vec<(FactsEdit, Missing)> = vec![
            (
                facts_edit(|f| f.boot_trigger = None),
                Missing::BootTrigger("no boot trigger".into()),
            ),
            (
                facts_edit(|f| f.boot_trigger.as_mut().unwrap().enabled = false),
                Missing::BootTrigger("the boot trigger is disabled".into()),
            ),
            (
                facts_edit(|f| {
                    f.boot_trigger.as_mut().unwrap().end_boundary =
                        Some("2026-02-01T00:00:00".into())
                }),
                Missing::BootTrigger("the boot trigger ends at 2026-02-01T00:00:00".into()),
            ),
            (
                facts_edit(|f| f.time_trigger = None),
                Missing::TimeTrigger("no time trigger".into()),
            ),
            (
                facts_edit(|f| f.time_trigger.as_mut().unwrap().enabled = false),
                Missing::TimeTrigger("the time trigger is disabled".into()),
            ),
            (
                facts_edit(|f| f.time_trigger.as_mut().unwrap().interval = None),
                Missing::TimeTrigger("the time trigger does not repeat".into()),
            ),
            (
                facts_edit(|f| f.time_trigger.as_mut().unwrap().interval = Some("PT1H".into())),
                Missing::TimeTrigger("the time trigger repeats every PT1H, not PT15M".into()),
            ),
            (
                facts_edit(|f| f.time_trigger.as_mut().unwrap().interval = Some("PT5M".into())),
                Missing::TimeTrigger("the time trigger repeats every PT5M, not PT15M".into()),
            ),
            (
                facts_edit(|f| f.time_trigger.as_mut().unwrap().duration = Some("P1D".into())),
                Missing::TimeTrigger("the repetition stops after P1D".into()),
            ),
            (
                facts_edit(|f| {
                    f.time_trigger.as_mut().unwrap().end_boundary =
                        Some("2026-02-01T00:00:00".into())
                }),
                Missing::TimeTrigger("the time trigger ends at 2026-02-01T00:00:00".into()),
            ),
            (facts_edit(|f| f.enabled = false), Missing::Disabled),
        ];
        for (edit, expected) in cases {
            let mut f = facts();
            edit(&mut f);
            assert_eq!(judge_job(&job, &f), vec![expected.clone()], "{expected:?}");
        }
        // An empty Duration repeats without end.
        let mut f = facts();
        f.time_trigger.as_mut().unwrap().duration = Some(String::new());
        assert_eq!(judge_job(&job, &f), vec![]);
        // Several missing: each its own value, in the order of the lines.
        let mut f = facts();
        f.program = "x".into();
        f.user_id = None;
        f.boot_trigger = None;
        f.time_trigger = None;
        f.enabled = false;
        let all = judge(
            &job,
            &f,
            &Protection {
                owner: Some("BU".into()),
                everybody: true,
                others: vec!["AU".into()],
            },
        );
        assert_eq!(all.len(), 7, "{all:?}");
        assert!(matches!(all[0], Missing::Action(_)));
        assert_eq!(all[1], Missing::Account(None));
        assert_eq!(all[5], Missing::Owner("BU".into()));
        assert_eq!(
            all[6],
            Missing::Writers(vec!["everybody (no DACL)".into(), "AU".into()])
        );
        assert_eq!(all[6].text(), "also changeable by: everybody (no DACL), AU");
    }

    #[test]
    fn protection_is_system_and_administrators_only() {
        assert_eq!(judge_protection(&protected()), vec![]);
        // icacls' saved form names no owner: not judged.
        let mut p = protected();
        p.owner = None;
        assert_eq!(judge_protection(&p), vec![]);
        p.owner = Some("S-1-5-32-544".into());
        assert_eq!(judge_protection(&p), vec![]);
        p.owner = Some("S-1-5-21-1-2-3-1001".into());
        assert_eq!(
            judge_protection(&p),
            vec![Missing::Owner("S-1-5-21-1-2-3-1001".into())]
        );
        let mut p = protected();
        p.others = vec!["BU".into()];
        assert_eq!(
            judge_protection(&p),
            vec![Missing::Writers(vec!["BU".into()])]
        );
        let mut p = protected();
        p.everybody = true;
        assert_eq!(
            judge_protection(&p),
            vec![Missing::Writers(vec!["everybody (no DACL)".into()])]
        );
    }

    #[test]
    fn an_unsupported_platform_says_so_for_every_call() {
        let s = Unsupported;
        let job = spec();
        let errors = [
            s.create(&job).unwrap_err(),
            s.run_now("x").unwrap_err(),
            s.read_back("x").unwrap_err(),
            s.protection("x").unwrap_err(),
            s.delete("x").unwrap_err(),
            s.exists("x").unwrap_err(),
        ];
        for (e, what) in errors.iter().zip([
            "create",
            "run now",
            "read back",
            "protection",
            "delete",
            "exists",
        ]) {
            assert_eq!(e, &SchedulerError::NotSupported { what });
            assert_eq!(
                e.to_string(),
                format!("not supported on this platform yet ({what})")
            );
        }
        // Linux and macOS have none yet; Windows has its tools.
        let no_env = |_: &str| -> Option<OsString> { None };
        let dir = std::env::temp_dir();
        for os in [Os::Linux, Os::MacOs] {
            assert_eq!(
                this_platform(os, &no_env, &dir).exists("x").unwrap_err(),
                SchedulerError::NotSupported { what: "exists" }
            );
        }
    }

    #[test]
    fn errors_show_the_code_and_never_need_the_text() {
        let e = SchedulerError::Exited {
            tool: "schtasks /Create".into(),
            code: Some(1),
            text: "ERROR: denied".into(),
        };
        assert_eq!(
            e.to_string(),
            "schtasks /Create exited with code 1 (it said: \"ERROR: denied\")"
        );
        let e = SchedulerError::Exited {
            tool: "t".into(),
            code: None,
            text: String::new(),
        };
        assert_eq!(e.to_string(), "t ended without an exit code");
        assert_eq!(
            SchedulerError::TimedOut {
                tool: "t".into(),
                seconds: 30
            }
            .to_string(),
            "t did not finish in 30 s and was stopped"
        );
    }
}
