//! The two files the bridge changes that are NOT its own, kept while it runs:
//!
//! * `--trust-file FILE` — the bridge's CA in another program's PEM file of trusted roots
//!   ([`crate::trust`]);
//! * `--manage-hosts` — the hosts line ([`crate::hosts`]).
//!
//! At start each is put in; every [`EVERY`] it is checked again (the other program's updater
//! may replace its file) and put in again if missing — the journal says so; at stop (the
//! service's Stop, the system's shutdown, Ctrl+C) each is taken out again, right after the
//! listeners close. A start that FAILS takes both out too ([`Keep::after_failed_start`]), so a
//! service that cannot start leaves nothing redirected behind it. Every edit first settles an
//! intent record left by a change that was cut short ([`crate::edit::recover`]).
//!
//! None of this ever stops the bridge from serving: a failure is a journal line saying what it
//! means and what to do. A failure that repeats is written again every [`REPEAT`], so that
//! somebody who looks at the journal later still finds it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::bridge::stopped;
use crate::edit::{Edited, Failure, Outcome};
use crate::hosts;
use crate::log::Log;
use crate::state::State;
use crate::trust::{self, Ca, Ours};

/// How often the files are checked while the bridge runs.
pub const EVERY: Duration = Duration::from_secs(600);
/// How often a failure that persists is written to the journal again.
pub const REPEAT: Duration = Duration::from_secs(3600);

pub struct Keep {
    /// The bridge's folder (for the hint how to undo by hand).
    pub dir: PathBuf,
    /// Its closed state folder: the intent records, the record of the untouched copy.
    pub state: State,
    pub trust: Option<(PathBuf, Ours)>,
    pub hosts: Option<PathBuf>,
    pub every: Duration,
    pub repeat: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moment {
    Start,
    Again,
}

/// What was last written to the journal about each file, and when.
#[derive(Default)]
struct Said {
    trust: Option<(String, Instant)>,
    hosts: Option<(String, Instant)>,
}

/// Is `line` to be written: a new one, or the same one again after `repeat`?
fn due(last: &Option<(String, Instant)>, line: &str, now: Instant, repeat: Duration) -> bool {
    match last {
        Some((said, at)) if said == line => now.saturating_duration_since(*at) >= repeat,
        _ => true,
    }
}

fn say(log: &Log, last: &mut Option<(String, Instant)>, line: String, repeat: Duration) {
    let now = Instant::now();
    if due(last, &line, now, repeat) {
        log.line(&line);
        *last = Some((line, now));
    }
}

fn with_note(text: String, edited: &Edited) -> String {
    match &edited.note {
        Some(note) => format!("{text}; note: {note}"),
        None => text,
    }
}

impl Keep {
    pub fn new(dir: &Path, trust: Option<(PathBuf, Ours)>, hosts: Option<PathBuf>) -> Self {
        Self {
            dir: dir.to_path_buf(),
            state: State::of_bridge(dir),
            trust,
            hosts,
            every: EVERY,
            repeat: REPEAT,
        }
    }

    /// For a start that failed: what to take out, from the options alone — the bridge's own CA
    /// if `bridge-ca.pem` can be read, else any CA a tls-bridge makes (by its name). And a note
    /// for the journal when it is the latter.
    pub fn after_failed_start(
        dir: &Path,
        trust_file: Option<&Path>,
        manage_hosts: bool,
    ) -> (Self, Option<String>) {
        let mut note = None;
        let trust = trust_file.map(|file| {
            let ours = match Ca::load(dir) {
                Ok(ca) => Ours::Ca(ca),
                Err(why) => {
                    note = Some(format!(
                        "the bridge's CA cannot be read ({why}): any CA of a tls-bridge is taken \
                         out of {}, recognised by its name",
                        file.display()
                    ));
                    Ours::AnyBridgeCa
                }
            };
            (file.to_path_buf(), ours)
        });
        (
            Self::new(dir, trust, manage_hosts.then(hosts::system_file)),
            note,
        )
    }

    pub fn is_empty(&self) -> bool {
        self.trust.is_none() && self.hosts.is_none()
    }

    /// Puts both in at start, checks them every [`Keep::every`], takes them out at the stop.
    pub async fn run(self: Arc<Self>, mut stop: watch::Receiver<bool>, log: Arc<Log>) {
        if self.is_empty() {
            return;
        }
        let mut said = Said::default();
        said = self.blocking(&log, said, Moment::Start).await;
        loop {
            tokio::select! {
                () = tokio::time::sleep(self.every) => {
                    said = self.blocking(&log, said, Moment::Again).await;
                }
                () = stopped(&mut stop) => break,
            }
        }
        let (keep, log) = (Arc::clone(&self), Arc::clone(&log));
        let _ = tokio::task::spawn_blocking(move || keep.undo(&log)).await;
    }

    async fn blocking(self: &Arc<Self>, log: &Arc<Log>, said: Said, moment: Moment) -> Said {
        let (keep, log) = (Arc::clone(self), Arc::clone(log));
        tokio::task::spawn_blocking(move || {
            let mut said = said;
            keep.ensure(&log, &mut said, moment);
            said
        })
        .await
        .unwrap_or_default()
    }

    fn ensure(&self, log: &Log, said: &mut Said, moment: Moment) {
        if let Some((file, ours)) = &self.trust {
            let line = match ours {
                Ours::Ca(ca) => trust_added(
                    file,
                    &self.state,
                    &trust::add(file, ca, &self.state),
                    moment,
                ),
                Ours::AnyBridgeCa => Some(format!(
                    "trust-file {}: the bridge's own CA is not known - not added",
                    file.display()
                )),
            };
            if let Some(line) = line {
                say(log, &mut said.trust, line, self.repeat);
            }
        }
        if let Some(file) = &self.hosts {
            let edited = hosts::add(file, &self.state.hosts_slot());
            if let Some(line) = hosts_added(&edited, moment) {
                say(log, &mut said.hosts, line, self.repeat);
            }
        }
    }

    /// Takes both out (at stop, after a failed start, and once more at `uninstall`).
    pub fn undo(&self, log: &Log) {
        if let Some((file, ours)) = &self.trust {
            let edited = trust::remove(file, ours, &self.state);
            log.line(&trust_removed(file, &self.dir, &self.state, &edited));
        }
        if let Some(file) = &self.hosts {
            log.line(&hosts_removed(&hosts::remove(
                file,
                &self.state.hosts_slot(),
            )));
        }
    }
}

const NO_TRUST: &str = "TLS 1.2 clients will not trust the bridge (client-tls-failed) while its \
                        CA is not in that file; the bridge serves on";

/// The line for an add the service is not allowed to make (repeated every [`REPEAT`]).
fn denied_add(name: &str) -> String {
    format!(
        "trust-file {name}: the CA NOT added: the service may not write this file (access \
         denied) - most likely the program's updater replaced the file and the right the install \
         granted went with it. To fix: run the install again as Administrator \
         (tls-bridge-service-install.cmd with the same -TrustFile): it grants the right on the \
         new file. Until then {NO_TRUST}"
    )
}

/// The journal line for an add (`None`: nothing worth a line — the periodic "already there").
fn trust_added(file: &Path, state: &State, edited: &Edited, moment: Moment) -> Option<String> {
    let name = file.display().to_string();
    let text = match (&edited.result, moment) {
        (Ok(Outcome::Changed { .. }), Moment::Start) => format!(
            "trust-file {name}: the bridge's CA added ({})",
            trust::copy_text(file, state)
        ),
        (Ok(Outcome::Changed { .. }), Moment::Again) => format!(
            "trust-file {name}: the bridge's CA was missing (the file replaced?) - added again"
        ),
        (Ok(Outcome::Left(why)), Moment::Again) if why == trust::ALREADY_IN => return None,
        (Ok(Outcome::Left(why)), _) => format!("trust-file {name}: {why}"),
        (Err(Failure::Untouched { denied: true, .. }), _) => denied_add(&name),
        (Err(failure), _) => format!("trust-file {name}: the CA NOT added: {failure}. {NO_TRUST}"),
    };
    Some(with_note(text, edited))
}

fn trust_removed(file: &Path, dir: &Path, state: &State, edited: &Edited) -> String {
    let name = file.display();
    let text = match &edited.result {
        Ok(Outcome::Changed { after, .. }) => format!(
            "trust-file {name}: the bridge's CA taken out; {}",
            trust::against_copy(file, after, state)
        ),
        Ok(Outcome::Left(why)) => format!("trust-file {name}: {why}"),
        Err(failure) => format!(
            "trust-file {name}: the CA could NOT be taken out: {failure}. By hand: tls-bridge \
             trust-file remove --dir \"{}\" --file \"{name}\" ({})",
            dir.display(),
            trust::copy_text(file, state)
        ),
    };
    with_note(text, edited)
}

fn hosts_added(edited: &Edited, moment: Moment) -> Option<String> {
    let text = match (&edited.result, moment) {
        (Ok(Outcome::Changed { .. }), Moment::Start) => format!(
            "hosts: line added '{}' ({})",
            hosts::LINE,
            hosts::flush_dns_cache()
        ),
        (Ok(Outcome::Changed { .. }), Moment::Again) => format!(
            "hosts: the line was missing - added again ({})",
            hosts::flush_dns_cache()
        ),
        (Ok(Outcome::Left(why)), Moment::Again) if why.contains("already there") => return None,
        (Ok(Outcome::Left(why)), _) => format!("hosts: {why}"),
        (Err(failure), _) => format!(
            "hosts: the line NOT added: {failure}. Clients that use the name reach the test \
             server directly; the bridge serves on"
        ),
    };
    Some(with_note(text, edited))
}

fn hosts_removed(edited: &Edited) -> String {
    let text = match &edited.result {
        Ok(Outcome::Changed { .. }) => {
            format!("hosts: line taken out ({})", hosts::flush_dns_cache())
        }
        Ok(Outcome::Left(why)) => format!("hosts: {why}"),
        Err(failure) => format!(
            "hosts: the line could NOT be taken out: {failure}. By hand: relay-hosts-off.cmd"
        ),
    };
    with_note(text, edited)
}

/// For `trust-file add/remove` by hand: did it end as asked (the CA in / out of the file)?
/// A file left alone for another reason (missing, no certificate block) or a failure is not.
pub fn trust_done(edited: &Edited) -> bool {
    match &edited.result {
        Ok(Outcome::Changed { .. }) => true,
        Ok(Outcome::Left(why)) => why == trust::ALREADY_IN || why == trust::NOT_IN,
        Err(_) => false,
    }
}

/// For `trust-file add/remove` by hand: what happened, in one line.
pub fn trust_report(
    file: &Path,
    dir: &Path,
    state: &State,
    edited: &Edited,
    adding: bool,
) -> String {
    if adding {
        trust_added(file, state, edited, Moment::Start).unwrap_or_default()
    } else {
        trust_removed(file, dir, state, edited)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::certs;
    use crate::tests::{TempDir, TestCa, DEADLINE};

    async fn line_with(
        lines: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
        needle: &str,
    ) -> String {
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            let line = tokio::time::timeout_at(deadline, lines.recv())
                .await
                .unwrap_or_else(|_| panic!("no line with {needle:?}"))
                .expect("the log is gone");
            if line.contains(needle) {
                return line;
            }
        }
    }

    fn keep(bridge: &Path, trust: Option<(PathBuf, Ours)>, hosts: Option<PathBuf>) -> Keep {
        Keep {
            every: Duration::from_millis(100),
            ..Keep::new(bridge, trust, hosts)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn put_in_at_start_again_when_replaced_and_taken_out_at_stop() {
        let dir = TempDir::new("keep-cycle");
        let bridge = dir.path().join("bridge");
        certs::init(&bridge).unwrap();
        let ca = Ca::load(&bridge).unwrap();
        let roots = dir.path().join("roots.pem");
        let original = TestCa::new("a root").pem().into_bytes();
        fs::write(&roots, &original).unwrap();
        let hosts_file = dir.path().join("hosts");
        let hosts_original = b"127.0.0.1 localhost\r\n".to_vec();
        fs::write(&hosts_file, &hosts_original).unwrap();

        let keep = Arc::new(keep(
            &bridge,
            Some((roots.clone(), Ours::Ca(ca.clone()))),
            Some(hosts_file.clone()),
        ));
        let (log, mut lines) = Log::capturing();
        let (stop, stopping) = watch::channel(false);
        let task = tokio::spawn(Arc::clone(&keep).run(stopping, Arc::new(log)));

        let line = line_with(&mut lines, "trust-file ").await;
        assert!(
            line.contains(": the bridge's CA added (the untouched copy "),
            "{line}"
        );
        assert!(line.contains(".orig-"), "{line}");
        let line = line_with(&mut lines, "hosts: ").await;
        assert!(
            line.contains(
                "hosts: line added '127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal'"
            ),
            "{line}"
        );
        assert!(trust::contents(&fs::read(&roots).unwrap()).contains(&Some(ca.der.clone())));

        // The other program's updater puts its own file back; the hosts line is taken out by
        // hand. Each as a whole new file (written beside, then renamed over it).
        for (path, bytes) in [(&roots, &original), (&hosts_file, &hosts_original)] {
            let fresh = dir.path().join("fresh");
            fs::write(&fresh, bytes).unwrap();
            fs::rename(&fresh, path).unwrap();
        }
        let line = line_with(&mut lines, "added again").await;
        let other = line_with(&mut lines, "added again").await;
        let both = format!("{line}\n{other}");
        assert!(
            both.contains("trust-file ") && both.contains("hosts: "),
            "{both}"
        );

        let _ = stop.send_replace(true);
        tokio::time::timeout(DEADLINE, task).await.unwrap().unwrap();
        let line = line_with(&mut lines, "trust-file ").await;
        assert!(
            line.contains(": the bridge's CA taken out; byte-identical to the untouched copy"),
            "{line}"
        );
        let line = line_with(&mut lines, "hosts: ").await;
        assert!(line.contains("hosts: line taken out"), "{line}");
        assert_eq!(fs::read(&roots).unwrap(), original);
        assert_eq!(fs::read(&hosts_file).unwrap(), hosts_original);
    }

    /// F1: after a start that failed, what an earlier run left is taken out — also when the
    /// bridge's own CA cannot be read (then by the name every bridge CA carries).
    #[test]
    fn a_failed_start_takes_out_what_an_earlier_run_left() {
        let dir = TempDir::new("keep-failed-start");
        let bridge = dir.path().join("bridge");
        certs::init(&bridge).unwrap();
        let ca = Ca::load(&bridge).unwrap();
        let roots = dir.path().join("roots.pem");
        let original = TestCa::new("a root").pem().into_bytes();
        let hosts_file = dir.path().join("hosts");
        let hosts_original = b"127.0.0.1 localhost\r\n".to_vec();
        for unreadable in [false, true] {
            fs::write(&roots, &original).unwrap();
            fs::write(&hosts_file, &hosts_original).unwrap();
            // An earlier run put both in and died.
            let state = State::of_bridge(&bridge);
            assert!(matches!(
                trust::add(&roots, &ca, &state).result,
                Ok(Outcome::Changed { .. })
            ));
            assert!(matches!(
                hosts::add(&hosts_file, &state.hosts_slot()).result,
                Ok(Outcome::Changed { .. })
            ));
            let ca_file = bridge.join(certs::CA_CERT);
            let ca_text = fs::read(&ca_file).unwrap();
            if unreadable {
                fs::remove_file(&ca_file).unwrap();
            }
            let (mut keep, note) = Keep::after_failed_start(&bridge, Some(&roots), false);
            keep.hosts = Some(hosts_file.clone());
            assert_eq!(note.is_some(), unreadable, "{note:?}");
            let (log, mut lines) = Log::capturing();
            keep.undo(&log);
            assert_eq!(
                fs::read(&roots).unwrap(),
                original,
                "unreadable={unreadable}"
            );
            assert_eq!(fs::read(&hosts_file).unwrap(), hosts_original);
            let mut said = Vec::new();
            while let Ok(line) = lines.try_recv() {
                said.push(line);
            }
            assert!(said[0].contains("the bridge's CA taken out"), "{said:?}");
            assert!(said[1].contains("hosts: line taken out"), "{said:?}");
            fs::write(&ca_file, ca_text).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_missing_file_is_said_once_and_never_created() {
        let dir = TempDir::new("keep-missing");
        let bridge = dir.path().join("bridge");
        certs::init(&bridge).unwrap();
        let roots = dir.path().join("absent.pem");
        let keep = Arc::new(Keep {
            every: Duration::from_millis(50),
            ..keep(
                &bridge,
                Some((roots.clone(), Ours::Ca(Ca::load(&bridge).unwrap()))),
                None,
            )
        });
        let (log, mut lines) = Log::capturing();
        let (stop, stopping) = watch::channel(false);
        let task = tokio::spawn(Arc::clone(&keep).run(stopping, Arc::new(log)));
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = stop.send_replace(true);
        tokio::time::timeout(DEADLINE, task).await.unwrap().unwrap();
        let mut said = Vec::new();
        while let Ok(line) = lines.try_recv() {
            said.push(line);
        }
        let missing: Vec<&String> = said
            .iter()
            .filter(|l| l.contains("does not exist"))
            .collect();
        // Once at start, once at the stop (the removal says it too).
        assert_eq!(missing.len(), 2, "{said:?}");
        assert!(!roots.exists());
    }

    /// F6: a failure that persists is written again after [`REPEAT`], not only once.
    #[test]
    fn a_failure_that_persists_is_written_again_on_a_schedule() {
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        let last = Some(("denied".to_owned(), start));
        assert!(!due(
            &last,
            "denied",
            start + Duration::from_secs(600),
            hour
        ));
        assert!(due(&last, "denied", start + hour, hour));
        assert!(due(&last, "something else", start, hour));
        assert!(due(&None, "denied", start, hour));
    }

    #[test]
    fn a_failure_says_what_it_means_and_what_to_do() {
        let file = Path::new("C:\\Vendor\\roots.pem");
        let dir = Path::new("C:\\ProgramData\\PrroTlsBridge");
        let state = State::of_bridge(Path::new("C:\\ProgramData\\PrroTlsBridge-absent"));
        let denied = Edited {
            result: Err(Failure::Untouched {
                why: "cannot open it for writing: Access is denied".to_owned(),
                denied: true,
            }),
            note: None,
        };
        let line = trust_added(file, &state, &denied, Moment::Again).unwrap();
        assert!(
            line.contains("run the install again as Administrator")
                && line.contains("it grants the right on the new file"),
            "{line}"
        );
        assert!(
            line.contains("TLS 1.2 clients will not trust the bridge"),
            "{line}"
        );
        let line = trust_removed(file, dir, &state, &denied);
        assert!(
            line.contains("By hand: tls-bridge trust-file remove --dir \"C:\\ProgramData\\PrroTlsBridge\" --file \"C:\\Vendor\\roots.pem\""),
            "{line}"
        );
        assert!(line.contains("no untouched copy was recorded"), "{line}");
        let line = hosts_removed(&denied);
        assert!(line.ends_with("By hand: relay-hosts-off.cmd"), "{line}");
        // The periodic "already there" is not worth a line.
        let left = Edited {
            result: Ok(Outcome::Left("the bridge's CA is already in it".to_owned())),
            note: None,
        };
        assert_eq!(trust_added(file, &state, &left, Moment::Again), None);
        assert!(trust_added(file, &state, &left, Moment::Start).is_some());
    }
}
