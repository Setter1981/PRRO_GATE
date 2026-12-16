//! The bridge's own closed folder for what it must remember about the files that are not its own
//! — `<dir>\state`: written by the service, readable by Administrators, by nobody else (the
//! install sets that; ordinary users can neither list nor read it).
//!
//! * `trust.intent`, `hosts.intent` — the intent records of in-place changes
//!   ([`crate::intent`]); empty when no change is under way; `*.kept-<time>` — records set aside
//!   for a person.
//! * `trust-copy.txt` — which untouched copy of the trusted-roots file the bridge made, and the
//!   SHA-256 of its bytes: only that copy is ever named or compared with, and only while its
//!   bytes still match.
//! * `bridge.lock` — held by the running bridge: a second one with the same folder does not
//!   start and touches nothing (so that its failed start cannot take out what the running one
//!   relies on).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::intent::Slot;

/// The state folder inside the bridge's folder.
pub const STATE_FOLDER: &str = "state";

/// SHA-256, from the crypto provider the bridge already uses (rustls with `ring`).
pub fn sha256(data: &[u8]) -> Vec<u8> {
    let suite = rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .expect("a TLS 1.3 suite");
    suite.common.hash_provider.hash(data).as_ref().to_vec()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The untouched copy of a trusted-roots file the bridge made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyRecord {
    /// The trusted-roots file it is a copy of.
    pub of: PathBuf,
    pub copy: PathBuf,
    pub sha256: String,
    /// When (UTC): as old as the install.
    pub made: String,
}

/// What [`State::check_copy`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyCheck {
    /// The recorded copy, its bytes as made.
    Good(Vec<u8>),
    /// No copy recorded for this file.
    None,
    /// Recorded, but not readable or not the bytes the bridge made: never used.
    Changed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub dir: PathBuf,
}

/// The running bridge's hold on its folder; released when dropped (or the process ends).
#[derive(Debug)]
pub struct RunLock {
    _file: File,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LockError {
    /// Another bridge holds it.
    Busy,
    Other(String),
}

impl State {
    /// The state folder of the bridge whose folder is `dir`.
    pub fn of_bridge(dir: &Path) -> Self {
        Self {
            dir: dir.join(STATE_FOLDER),
        }
    }

    pub fn trust_slot(&self) -> Slot {
        Slot::new(&self.dir, "trust")
    }

    pub fn hosts_slot(&self) -> Slot {
        Slot::new(&self.dir, "hosts")
    }

    fn copy_file(&self) -> PathBuf {
        self.dir.join("trust-copy.txt")
    }

    /// The recorded copy (if any).
    pub fn read_copy(&self) -> Option<CopyRecord> {
        let text = fs::read_to_string(self.copy_file()).ok()?;
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
                .map(str::to_owned)
        };
        Some(CopyRecord {
            of: PathBuf::from(field("of")?),
            copy: PathBuf::from(field("copy")?),
            sha256: field("sha256")?,
            made: field("made")?,
        })
    }

    pub fn write_copy(&self, record: &CopyRecord) -> Result<(), String> {
        let fail = |e: std::io::Error| format!("{}: {e}", self.copy_file().display());
        fs::create_dir_all(&self.dir).map_err(fail)?;
        let text = format!(
            "of {}\ncopy {}\nsha256 {}\nmade {}\n",
            record.of.display(),
            record.copy.display(),
            record.sha256,
            record.made
        );
        let mut file = File::create(self.copy_file()).map_err(fail)?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(fail)
    }

    /// The copy recorded for `file`, checked against its recorded SHA-256.
    pub fn check_copy(&self, file: &Path) -> (Option<CopyRecord>, CopyCheck) {
        let Some(record) = self.read_copy().filter(|r| r.of == file) else {
            return (None, CopyCheck::None);
        };
        let check = match fs::read(&record.copy) {
            Err(e) => CopyCheck::Changed(format!("it cannot be read ({e})")),
            Ok(bytes) if hex(&sha256(&bytes)) != record.sha256 => CopyCheck::Changed(
                "its bytes are not the ones the bridge made (changed since)".to_owned(),
            ),
            Ok(bytes) => CopyCheck::Good(bytes),
        };
        (Some(record), check)
    }

    /// Only one bridge runs with this folder at a time.
    pub fn lock(&self) -> Result<RunLock, LockError> {
        let fail = |e: std::io::Error| LockError::Other(format!("{}: {e}", self.dir.display()));
        fs::create_dir_all(&self.dir).map_err(fail)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("bridge.lock"))
            .map_err(fail)?;
        match file.try_lock() {
            Ok(()) => Ok(RunLock { _file: file }),
            Err(TryLockError::WouldBlock) => Err(LockError::Busy),
            Err(TryLockError::Error(e)) => Err(fail(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;

    #[test]
    fn sha256_known_answer() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn only_one_bridge_holds_the_folder() {
        let dir = TempDir::new("state-lock");
        let state = State::of_bridge(dir.path());
        let held = state.lock().unwrap();
        assert_eq!(state.lock().unwrap_err(), LockError::Busy);
        drop(held);
        assert!(state.lock().is_ok());
    }

    #[test]
    fn the_copy_is_named_only_while_its_bytes_are_the_ones_made() {
        let dir = TempDir::new("state-copy");
        let state = State::of_bridge(dir.path());
        let file = dir.path().join("roots.pem");
        let copy = dir.path().join("roots.pem.orig-2026-12-17");
        assert_eq!(state.check_copy(&file), (None, CopyCheck::None));
        fs::write(&copy, b"the roots").unwrap();
        let record = CopyRecord {
            of: file.clone(),
            copy: copy.clone(),
            sha256: hex(&sha256(b"the roots")),
            made: "2026-12-17T08:00:00.000Z".to_owned(),
        };
        state.write_copy(&record).unwrap();
        assert_eq!(
            state.check_copy(&file),
            (Some(record.clone()), CopyCheck::Good(b"the roots".to_vec()))
        );
        // Recorded for another file: not this one's.
        assert_eq!(
            state.check_copy(&dir.path().join("other.pem")).1,
            CopyCheck::None
        );
        // Somebody wrote into the copy: never used.
        fs::write(&copy, b"planted roots").unwrap();
        assert!(
            matches!(state.check_copy(&file).1, CopyCheck::Changed(why) if why.contains("not the ones"))
        );
    }
}
