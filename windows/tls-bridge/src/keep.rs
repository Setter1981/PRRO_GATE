//! The two files the bridge changes that are NOT its own, kept while it runs:
//!
//! * `--trust-file FILE` — the bridge's CA in another program's PEM file of trusted roots
//!   ([`crate::trust`]);
//! * `--manage-hosts` — the hosts line ([`crate::hosts`]).
//!
//! At start each is put in; every [`EVERY`] it is checked again (the other program's updater
//! may replace its file) and put in again if missing — the journal says so; at stop (the
//! service's Stop, the system's shutdown, Ctrl+C) each is taken out again, right after the
//! listeners close. After a crash both stay; the next start finds them (nothing is doubled).
//!
//! None of this ever stops the bridge from serving: a failure is a journal line saying what it
//! means (without the CA in the file, TLS 1.2 clients do not trust the bridge; without the
//! hosts line, clients reach the test server directly). A failure that repeats is written once.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::bridge::stopped;
use crate::edit::{Edited, Outcome};
use crate::hosts;
use crate::log::Log;
use crate::trust::{self, Ca};

/// How often the files are checked while the bridge runs.
pub const EVERY: Duration = Duration::from_secs(600);

pub struct Keep {
    /// The bridge's folder (for the hint how to undo by hand).
    pub dir: PathBuf,
    pub trust: Option<(PathBuf, Ca)>,
    pub hosts: Option<PathBuf>,
    pub every: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moment {
    Start,
    Again,
}

/// What was last written to the journal about each file (a line that repeats is written once).
#[derive(Default)]
struct Said {
    trust: Option<String>,
    hosts: Option<String>,
}

fn say(log: &Log, last: &mut Option<String>, line: String) {
    if last.as_deref() != Some(line.as_str()) {
        log.line(&line);
        *last = Some(line);
    }
}

fn with_note(text: String, edited: &Edited) -> String {
    match &edited.note {
        Some(note) => format!("{text}; note: {note}"),
        None => text,
    }
}

impl Keep {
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
        if let Some((file, ca)) = &self.trust {
            let edited = trust::add(file, ca);
            let line = trust_added(file, &edited, moment);
            if let Some(line) = line {
                say(log, &mut said.trust, line);
            }
        }
        if let Some(file) = &self.hosts {
            let edited = hosts::add(file);
            if let Some(line) = hosts_added(&edited, moment) {
                say(log, &mut said.hosts, line);
            }
        }
    }

    /// Takes both out (also what `uninstall` calls once more, as an administrator).
    pub fn undo(&self, log: &Log) {
        if let Some((file, ca)) = &self.trust {
            log.line(&trust_removed(file, &self.dir, &trust::remove(file, ca)));
        }
        if let Some(file) = &self.hosts {
            log.line(&hosts_removed(&hosts::remove(file)));
        }
    }
}

const NO_TRUST: &str = "TLS 1.2 clients will not trust the bridge (client-tls-failed) while its \
                        CA is not in that file; the bridge serves on";

/// The journal line for an add (`None`: nothing worth a line — the periodic "already there").
fn trust_added(file: &Path, edited: &Edited, moment: Moment) -> Option<String> {
    let name = file.display();
    let text = match (&edited.result, moment) {
        (Ok(Outcome::Changed { .. }), Moment::Start) => {
            let copy = trust::copies(file)
                .first()
                .map_or_else(|| "none".to_owned(), |c| c.display().to_string());
            format!("trust-file {name}: the bridge's CA added (untouched copy: {copy})")
        }
        (Ok(Outcome::Changed { .. }), Moment::Again) => format!(
            "trust-file {name}: the bridge's CA was missing (the file replaced?) - added again"
        ),
        (Ok(Outcome::Left(why)), Moment::Again) if why == trust::ALREADY_IN => return None,
        (Ok(Outcome::Left(why)), _) => format!("trust-file {name}: {why}"),
        (Err(failure), _) => format!("trust-file {name}: the CA NOT added: {failure}. {NO_TRUST}"),
    };
    Some(with_note(text, edited))
}

fn trust_removed(file: &Path, dir: &Path, edited: &Edited) -> String {
    let name = file.display();
    let text = match &edited.result {
        Ok(Outcome::Changed { after, .. }) => format!(
            "trust-file {name}: the bridge's CA taken out; {}",
            trust::against_copy(file, after)
        ),
        Ok(Outcome::Left(why)) => format!("trust-file {name}: {why}"),
        Err(failure) => format!(
            "trust-file {name}: the CA could NOT be taken out: {failure}. By hand: tls-bridge \
             trust-file remove --dir \"{}\" --file \"{name}\"",
            dir.display()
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
pub fn trust_report(file: &Path, dir: &Path, edited: &Edited, adding: bool) -> String {
    if adding {
        trust_added(file, edited, Moment::Start).unwrap_or_default()
    } else {
        trust_removed(file, dir, edited)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::certs;
    use crate::edit::Failure;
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

        let keep = Arc::new(Keep {
            dir: bridge.clone(),
            trust: Some((roots.clone(), ca.clone())),
            hosts: Some(hosts_file.clone()),
            every: Duration::from_millis(100),
        });
        let (log, mut lines) = Log::capturing();
        let (stop, stopping) = watch::channel(false);
        let task = tokio::spawn(Arc::clone(&keep).run(stopping, Arc::new(log)));

        let line = line_with(&mut lines, "trust-file ").await;
        assert!(
            line.contains(": the bridge's CA added (untouched copy: "),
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
        assert_eq!(trust::copies(&roots).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_missing_file_is_said_once_and_never_created() {
        let dir = TempDir::new("keep-missing");
        let bridge = dir.path().join("bridge");
        certs::init(&bridge).unwrap();
        let roots = dir.path().join("absent.pem");
        let keep = Arc::new(Keep {
            dir: bridge.clone(),
            trust: Some((roots.clone(), Ca::load(&bridge).unwrap())),
            hosts: None,
            every: Duration::from_millis(50),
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

    #[test]
    fn a_failure_says_what_it_means_and_how_to_undo_by_hand() {
        let file = Path::new("C:\\Vendor\\roots.pem");
        let dir = Path::new("C:\\ProgramData\\PrroTlsBridge");
        let failed = Edited {
            result: Err(Failure::Untouched {
                why: "cannot open it for writing: Access is denied".to_owned(),
                denied: true,
            }),
            note: None,
        };
        let line = trust_added(file, &failed, Moment::Again).unwrap();
        assert!(
            line.contains("the CA NOT added: cannot open it for writing"),
            "{line}"
        );
        assert!(
            line.contains("TLS 1.2 clients will not trust the bridge"),
            "{line}"
        );
        let line = trust_removed(file, dir, &failed);
        assert!(
            line.contains("By hand: tls-bridge trust-file remove --dir \"C:\\ProgramData\\PrroTlsBridge\" --file \"C:\\Vendor\\roots.pem\""),
            "{line}"
        );
        let line = hosts_removed(&failed);
        assert!(line.ends_with("By hand: relay-hosts-off.cmd"), "{line}");
        // The periodic "already there" is not worth a line.
        let left = Edited {
            result: Ok(Outcome::Left("the bridge's CA is already in it".to_owned())),
            note: None,
        };
        assert_eq!(trust_added(file, &left, Moment::Again), None);
        assert!(trust_added(file, &left, Moment::Start).is_some());
    }
}
