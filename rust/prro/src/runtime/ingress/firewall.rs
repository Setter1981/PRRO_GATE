//! The rule of the Windows firewall that lets a register's network listener be reached.
//!
//! Windows drops what comes from other computers until a rule lets the port in, and whoever turned
//! "accept from the network" on asked for exactly that. So the action that turns it on
//! (`admin_w4_z0::set_network_by`, both of its entrances) makes the rule, and the one that turns it off
//! takes the rule away. The rule lets in the shop's own network only (`remoteip=LocalSubnet`), whatever
//! kind Windows takes that network for, and only to this program.
//!
//! * [`allow`], [`forget`], [`look`] — what `netsh` is told: lists of arguments, each its own string.
//!   Nothing passes through a shell, and the port is the only thing taken from a setting.
//! * [`Firewall`] — runs them. On any other system it does nothing and says so: there the firewall is
//!   the administrator's.
//!
//! The firewall is never a reason to refuse a setting: what could not be done comes back as
//! [`Outcome::Failed`] with the command a person can run as administrator.

use std::io;
use std::sync::Arc;

use async_trait::async_trait;

/// The name every rule made here begins with; the port follows. The uninstaller
/// (`windows/setup/rig-trust.ps1`) finds the rules by it.
pub const RULE_PREFIX: &str = "PRRO Gateway";

fn rule_name(port: u16) -> String {
    format!("name={RULE_PREFIX} {port}")
}

fn list(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// Let the shop's own network in to `port` of `program`.
pub fn allow(port: u16, program: &str) -> Vec<String> {
    list(&[
        "advfirewall",
        "firewall",
        "add",
        "rule",
        &rule_name(port),
        "dir=in",
        "action=allow",
        "protocol=TCP",
        &format!("localport={port}"),
        "remoteip=LocalSubnet",
        "profile=any",
        &format!("program={program}"),
    ])
}

/// Take away every rule of `port`'s name.
pub fn forget(port: u16) -> Vec<String> {
    list(&[
        "advfirewall",
        "firewall",
        "delete",
        "rule",
        &rule_name(port),
    ])
}

/// Is there a rule of `port`'s name: `netsh` ends with 0 when there is, with 1 when there is none.
pub fn look(port: u16) -> Vec<String> {
    list(&["advfirewall", "firewall", "show", "rule", &rule_name(port)])
}

/// The same as a line a person can paste into a command window run as administrator.
pub fn command_line(args: &[String]) -> String {
    let mut line = String::from("netsh");
    for arg in args {
        line.push(' ');
        match arg.split_once('=') {
            Some((name, value)) if value.contains(' ') => {
                line.push_str(&format!("{name}=\"{value}\""));
            }
            _ => line.push_str(arg),
        }
    }
    line
}

/// Runs `netsh` with a list of arguments and says how it ended.
#[async_trait]
pub trait Netsh: Send + Sync {
    async fn run(&self, args: &[String]) -> io::Result<i32>;
}

/// What came of [`Firewall::allow`] or [`Firewall::forget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not Windows: nothing was done.
    NotWindows,
    Done,
    /// The firewall is as it was, or without the rule; `command` does by hand what was not done.
    Failed {
        why: String,
        command: String,
    },
}

/// The rule of a port, as [`Firewall::look`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    There,
    /// Other computers are not let in; `command` lets them.
    Missing {
        command: String,
    },
    /// The firewall could not be asked.
    NotKnown {
        why: String,
        command: String,
    },
}

/// The computer's firewall. Cheap to clone.
#[derive(Clone)]
pub struct Firewall {
    /// `None` — not Windows.
    netsh: Option<Arc<dyn Netsh>>,
    program: String,
}

impl Firewall {
    /// The one of this computer, for the program that runs now. A test build has none: the tests must
    /// not change the firewall of the computer they run on.
    pub fn of_this_system() -> Self {
        #[cfg(all(windows, not(feature = "test-support")))]
        let netsh: Option<Arc<dyn Netsh>> = Some(Arc::new(system::SystemNetsh));
        #[cfg(not(all(windows, not(feature = "test-support"))))]
        let netsh = None;
        // A running program always knows its path on Windows, the only place it is used.
        let program = std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "prro.exe".into());
        Self { netsh, program }
    }

    /// A Windows firewall reached through `netsh`, for the program at `program`.
    pub fn through(netsh: Arc<dyn Netsh>, program: &str) -> Self {
        Self {
            netsh: Some(netsh),
            program: program.to_string(),
        }
    }

    /// Let the shop's network in to `port`. Asked twice, there is still one rule: the one of the same
    /// name is taken away first. That there was none is not a failure.
    pub async fn allow(&self, port: u16) -> Outcome {
        let Some(netsh) = &self.netsh else {
            return Outcome::NotWindows;
        };
        let add = allow(port, &self.program);
        let ended = match netsh.run(&forget(port)).await {
            Ok(_) => netsh.run(&add).await,
            Err(e) => Err(e),
        };
        outcome(ended, &add)
    }

    /// Take the rule of `port` away. That there was none is not a failure.
    pub async fn forget(&self, port: u16) -> Outcome {
        let Some(netsh) = &self.netsh else {
            return Outcome::NotWindows;
        };
        let delete = forget(port);
        let ended = netsh.run(&delete).await;
        if matches!(ended, Ok(code) if code != 0)
            && matches!(self.look(port).await, Some(Rule::Missing { .. }))
        {
            return Outcome::Done;
        }
        outcome(ended, &delete)
    }

    /// The rule of `port` as it is now; `None` — not Windows. Changes nothing.
    pub async fn look(&self, port: u16) -> Option<Rule> {
        let netsh = self.netsh.as_ref()?;
        let command = command_line(&allow(port, &self.program));
        Some(match netsh.run(&look(port)).await {
            Ok(0) => Rule::There,
            Ok(1) => Rule::Missing { command },
            Ok(code) => Rule::NotKnown {
                why: ended_with(code),
                command,
            },
            Err(e) => Rule::NotKnown {
                why: e.to_string(),
                command,
            },
        })
    }

    /// What is left for a person to do by hand so that the rule of `port` is as the register's setting
    /// says — there when it `accepts` from the network, gone when it does not. `None` — nothing.
    pub async fn left_to_do(&self, port: u16, accepts: bool) -> Option<String> {
        match (self.look(port).await?, accepts) {
            (Rule::Missing { command } | Rule::NotKnown { command, .. }, true) => Some(command),
            (Rule::There, false) => Some(command_line(&forget(port))),
            _ => None,
        }
    }
}

fn ended_with(code: i32) -> String {
    format!("netsh ended with code {code}")
}

fn outcome(ended: io::Result<i32>, args: &[String]) -> Outcome {
    let why = match ended {
        Ok(0) => return Outcome::Done,
        Ok(code) => ended_with(code),
        Err(e) => e.to_string(),
    };
    Outcome::Failed {
        why,
        command: command_line(args),
    }
}

/// The real `netsh`. Everything that can be tried without Windows is above.
#[cfg(windows)]
#[cfg_attr(feature = "test-support", allow(dead_code))]
mod system {
    use std::io;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;

    use async_trait::async_trait;

    pub(super) struct SystemNetsh;

    /// A settings page must not hang on a firewall that does not answer.
    const PATIENCE: Duration = Duration::from_secs(10);
    /// The service has no window, and none may flash on the till's screen.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[async_trait]
    impl super::Netsh for SystemNetsh {
        async fn run(&self, args: &[String]) -> io::Result<i32> {
            let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
            // By its full path: never a program of the same name from another folder.
            let netsh = PathBuf::from(windows).join("System32").join("netsh.exe");
            let run = tokio::process::Command::new(netsh)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .kill_on_drop(true)
                .status();
            match tokio::time::timeout(PATIENCE, run).await {
                Ok(ended) => Ok(ended?.code().unwrap_or(-1)),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "netsh did not answer in 10 s",
                )),
            }
        }
    }
}
