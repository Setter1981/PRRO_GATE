//! Changing a file that is NOT the bridge's own (another program's trusted-roots file, the hosts
//! file) so that it can never be left broken.
//!
//! **In place, not replaced.** An atomic replace (a temporary file beside it, then
//! `ReplaceFileW`, which keeps the file's ACL) needs the right to create files in that folder.
//! For another program's folder that right is too broad — it would let the bridge's service
//! account drop a file (a DLL) beside the program that sells; for `System32\drivers\etc` the
//! same. So the service gets read and write on exactly the one file, nothing on the folder, and
//! the change is made in place with the least possible rewriting:
//!
//! * the file is opened for reading and writing with NO sharing (Windows: share mode 0 — the
//!   other program cannot read a half-written file; it gets "in use" for those milliseconds);
//! * a change is `keep` bytes left as they are + a new `tail`: adding is a pure append, taking
//!   our block out again (it is the last thing in the file) is a pure truncation — the bytes
//!   before `keep` are never written;
//! * the intended content is checked BEFORE anything is written (a planner bug writes nothing);
//! * after writing, the file is read back and must be byte-identical to the intended content and
//!   pass the caller's check (every block that parsed before still parses, byte-equal, count
//!   +1 / −1); on ANY mismatch or I/O error the previous bytes are written back and read back
//!   again ([`Failure::Restored`]); only if that also fails is the file reported possibly
//!   broken ([`Failure::Broken`]) — the untouched copy kept beside it is then the way back;
//! * a read-only attribute is taken off for the change and put back after (also on failure);
//! * a file that is held open by another program is tried again for a short while.
//!
//! What stays possible: a power cut in the very milliseconds of the write. An append cut short
//! leaves a partial block at the end; a cut truncation leaves the file as it was.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

/// How often, and how far apart, an open is tried again while another program holds the file.
const IN_USE_TRIES: u32 = 10;
const IN_USE_PAUSE: Duration = Duration::from_millis(200);

/// What the caller wants done with the bytes it was shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Nothing to do, and why (already there, not there, not a file to touch).
    Leave(String),
    /// New content = the first `keep` bytes as they are + `tail`.
    Change { keep: usize, tail: Vec<u8> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing written (the reason).
    Left(String),
    /// Written and verified: the content before and after.
    Changed { before: Vec<u8>, after: Vec<u8> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Nothing was written (cannot open or read it, or the change would not check).
    /// `denied`: no right to open it for writing.
    Untouched { why: String, denied: bool },
    /// Written, then found wrong (or an I/O error came); the previous bytes are back, verified.
    Restored(String),
    /// Written, found wrong, and the previous bytes could not be put back: the file may be
    /// broken.
    Broken(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Untouched { why, .. } => write!(f, "{why}; nothing was written"),
            Failure::Restored(why) => {
                write!(
                    f,
                    "{why}; the previous content was written back and checked"
                )
            }
            Failure::Broken(why) => write!(
                f,
                "{why}; AND the previous content could not be written back - the file may be \
                 BROKEN: put back its untouched copy"
            ),
        }
    }
}

/// The result of [`edit`], and a note when the read-only attribute could not be put back.
#[derive(Debug)]
pub struct Edited {
    pub result: Result<Outcome, Failure>,
    pub note: Option<String>,
}

/// Changes `path` in place as `decide` says, after `check` has accepted the intended content,
/// and verifies it (see the module). `copy_first`: where to keep an untouched copy of the file
/// before the first byte is written (never overwritten; a failure to make it is a note, not a
/// refusal). A file that does not exist is left alone.
pub fn edit(
    path: &Path,
    decide: impl FnOnce(&[u8]) -> Decision,
    check: impl Fn(&[u8]) -> Result<(), String>,
    copy_first: Option<&Path>,
) -> Edited {
    edit_with(path, decide, check, copy_first, |_| Ok(()))
}

/// [`edit`] with a hook between the write and the read-back (the tests' fault seam).
pub(crate) fn edit_with(
    path: &Path,
    decide: impl FnOnce(&[u8]) -> Decision,
    check: impl Fn(&[u8]) -> Result<(), String>,
    copy_first: Option<&Path>,
    after_write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Edited {
    let metadata = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => {
            return Edited {
                result: Ok(Outcome::Left("not a file: not touched".to_owned())),
                note: None,
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Edited {
                result: Ok(Outcome::Left("does not exist: not created".to_owned())),
                note: None,
            }
        }
        Err(e) => {
            return Edited {
                result: Err(untouched("cannot look at it", &e)),
                note: None,
            }
        }
    };
    let original = metadata.permissions();
    let was_read_only = original.readonly();
    if was_read_only {
        if let Err(e) = fs::set_permissions(path, writable(&original)) {
            return Edited {
                result: Err(untouched(
                    "it is read-only and the mark cannot be taken off",
                    &e,
                )),
                note: None,
            };
        }
    }
    let opened = edit_open(path, decide, check, copy_first, after_write);
    let mut notes = Vec::new();
    if was_read_only {
        if let Err(e) = fs::set_permissions(path, original) {
            notes.push(format!(
                "the read-only mark could not be put back ({e}): the file is writable now"
            ));
        }
    }
    let result = opened.map(|(outcome, copy_note)| {
        notes.extend(copy_note);
        outcome
    });
    Edited {
        result,
        note: (!notes.is_empty()).then(|| notes.join("; ")),
    }
}

/// The same permissions with writing allowed for the owner (Windows: the read-only mark off;
/// Unix: the owner's write bit, nobody else's).
#[cfg_attr(not(unix), allow(clippy::permissions_set_readonly_false))]
pub(crate) fn writable(permissions: &fs::Permissions) -> fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::Permissions::from_mode(permissions.mode() | 0o200)
    }
    #[cfg(not(unix))]
    {
        let mut writable = permissions.clone();
        writable.set_readonly(false);
        writable
    }
}

fn untouched(what: &str, e: &io::Error) -> Failure {
    Failure::Untouched {
        why: format!("{what}: {e}"),
        denied: e.kind() == io::ErrorKind::PermissionDenied,
    }
}

/// Opened read + write, not shared, tried again while another program holds it.
fn open_exclusive(path: &Path) -> io::Result<File> {
    let mut tries = 0;
    loop {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        match options.open(path) {
            Err(e) if in_use(&e) && tries + 1 < IN_USE_TRIES => {
                tries += 1;
                std::thread::sleep(IN_USE_PAUSE);
            }
            other => return other,
        }
    }
}

/// ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION on Windows.
fn in_use(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33))
}

fn read_all(file: &mut File) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `bytes[keep..]` replaced by `tail`, flushed to the disk.
fn write_tail(file: &mut File, keep: usize, tail: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(keep as u64))?;
    file.write_all(tail)?;
    file.set_len((keep + tail.len()) as u64)?;
    file.sync_all()
}

type Opened = (Outcome, Option<String>);

fn edit_open(
    path: &Path,
    decide: impl FnOnce(&[u8]) -> Decision,
    check: impl Fn(&[u8]) -> Result<(), String>,
    copy_first: Option<&Path>,
    after_write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<Opened, Failure> {
    let mut file = open_exclusive(path).map_err(|e| untouched("cannot open it for writing", &e))?;
    let before = read_all(&mut file).map_err(|e| untouched("cannot read it", &e))?;
    let (keep, tail) = match decide(&before) {
        Decision::Leave(why) => return Ok((Outcome::Left(why), None)),
        Decision::Change { keep, tail } => (keep, tail),
    };
    if keep > before.len() {
        return Err(Failure::Untouched {
            why: format!("internal: keep {keep} > {} bytes", before.len()),
            denied: false,
        });
    }
    let mut intended = before[..keep].to_vec();
    intended.extend_from_slice(&tail);
    if let Err(why) = check(&intended) {
        return Err(Failure::Untouched {
            why: format!("the change would not check ({why})"),
            denied: false,
        });
    }
    let copy_note = copy_first.and_then(|copy| keep_copy(copy, &before));

    let written = write_tail(&mut file, keep, &tail)
        .and_then(|()| after_write(&mut file))
        .and_then(|()| read_all(&mut file));
    let problem = match written {
        Err(e) => format!("writing it failed: {e}"),
        Ok(after) if after != intended => "read back, it is not what was written".to_owned(),
        Ok(after) => match check(&after) {
            Err(why) => format!("read back, it does not check ({why})"),
            Ok(()) => return Ok((Outcome::Changed { before, after }, copy_note)),
        },
    };
    // Only what was written is written back — unless the bytes before it are not as they were
    // either (they never are touched by the change itself): then all of it.
    let from = match read_all(&mut file) {
        Ok(now) if now.get(..keep) == Some(&before[..keep]) => keep,
        _ => 0,
    };
    let restored = write_tail(&mut file, from, &before[from..])
        .and_then(|()| read_all(&mut file))
        .map(|bytes| bytes == before);
    match restored {
        Ok(true) => Err(Failure::Restored(problem)),
        Ok(false) => Err(Failure::Broken(format!(
            "{problem}; written back, it still differs"
        ))),
        Err(e) => Err(Failure::Broken(format!(
            "{problem}; writing back failed: {e}"
        ))),
    }
}

/// The untouched copy, made once: an existing file is never overwritten.
fn keep_copy(copy: &Path, bytes: &[u8]) -> Option<String> {
    let made = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(copy)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()));
    match made {
        Ok(()) => None,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
        Err(e) => Some(format!(
            "no untouched copy could be kept at {} ({e}); the change was made anyway",
            copy.display()
        )),
    }
}

/// `\r\n` if the file's last line break is one, else `\n`; `default` when it has none.
pub fn line_ending<'a>(bytes: &[u8], default: &'a [u8]) -> &'a [u8] {
    match bytes.iter().rposition(|&b| b == b'\n') {
        Some(at) if at > 0 && bytes[at - 1] == b'\r' => b"\r\n",
        Some(_) => b"\n",
        None => default,
    }
}

/// A byte-order mark of UTF-16 (either order): such a file is never touched — an ASCII line or
/// block appended to it would break it.
pub fn is_utf16(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF])
}

/// The line break right before `at` (`\r\n`, `\n` or `\r`): its length, 0 if none.
pub fn break_before(bytes: &[u8], at: usize) -> usize {
    if at >= 2 && &bytes[at - 2..at] == b"\r\n" {
        2
    } else if at >= 1 && matches!(bytes[at - 1], b'\n' | b'\r') {
        1
    } else {
        0
    }
}

/// The line break starting at `at`: its length, 0 if none.
pub fn break_at(bytes: &[u8], at: usize) -> usize {
    match bytes.get(at..) {
        Some([b'\r', b'\n', ..]) => 2,
        Some([b'\n' | b'\r', ..]) => 1,
        _ => 0,
    }
}

/// `bytes` with the `spans` (sorted, not overlapping) cut out, as a [`Decision::Change`]: the
/// bytes before the first span are kept as they are.
pub fn cut(bytes: &[u8], spans: &[(usize, usize)]) -> Decision {
    let Some(&(first, _)) = spans.first() else {
        return Decision::Leave("nothing to cut".to_owned());
    };
    let mut tail = Vec::new();
    let mut from = first;
    for &(start, end) in spans {
        tail.extend_from_slice(&bytes[from..start]);
        from = end;
    }
    tail.extend_from_slice(&bytes[from..]);
    Decision::Change { keep: first, tail }
}

/// Where a span that is a whole line (or block) `[start, end)` reaches to when it is cut: its
/// own line break after it; or, at the very end of a file without a final line break, the line
/// break BEFORE it (so the file keeps having no final line break).
pub fn whole_line_span(bytes: &[u8], start: usize, end: usize) -> (usize, usize) {
    match break_at(bytes, end) {
        0 => (start - break_before(bytes, start), end),
        n => (start, end + n),
    }
}

/// Appending `piece` (a line, or a block of lines joined by `eol`) as a [`Decision`]: after the
/// file's final line break, ending with one; or, when the file has no final line break, after
/// a new one and WITHOUT one at the end (the file's final-newline state is kept).
pub fn append(bytes: &[u8], piece: &[u8], eol: &[u8]) -> Decision {
    let mut tail = Vec::new();
    if bytes.is_empty() || matches!(bytes.last(), Some(b'\n' | b'\r')) {
        tail.extend_from_slice(piece);
        tail.extend_from_slice(eol);
    } else {
        tail.extend_from_slice(eol);
        tail.extend_from_slice(piece);
    }
    Decision::Change {
        keep: bytes.len(),
        tail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;

    fn apply(bytes: &[u8], decision: Decision) -> Vec<u8> {
        match decision {
            Decision::Change { keep, tail } => [&bytes[..keep], &tail[..]].concat(),
            Decision::Leave(why) => panic!("left: {why}"),
        }
    }

    #[test]
    fn appending_keeps_the_final_newline_state_and_cutting_undoes_it() {
        for (before, eol) in [
            (&b"a\nb\n"[..], &b"\n"[..]),
            (b"a\r\nb\r\n", b"\r\n"),
            (b"a\nb", b"\n"),
            (b"a\r\nb", b"\r\n"),
        ] {
            let added = apply(before, append(before, b"X1\nX2", eol));
            assert_eq!(
                added.ends_with(b"\n"),
                before.ends_with(b"\n"),
                "{before:?} -> {added:?}"
            );
            let start = added.windows(2).position(|w| w == b"X1").unwrap();
            let end = start + b"X1\nX2".len();
            let span = whole_line_span(&added, start, end);
            assert_eq!(apply(&added, cut(&added, &[span])), before, "{added:?}");
        }
    }

    #[test]
    fn line_breaks_are_found_as_they_are() {
        assert_eq!(line_ending(b"a\r\nb\r\n", b"\n"), b"\r\n");
        assert_eq!(line_ending(b"a\r\nb\nc", b"\r\n"), b"\n");
        assert_eq!(line_ending(b"abc", b"\r\n"), b"\r\n");
        assert_eq!(break_before(b"a\r\nb", 3), 2);
        assert_eq!(break_before(b"a\nb", 2), 1);
        assert_eq!(break_before(b"ab", 1), 0);
        assert_eq!(break_at(b"a\r\n", 1), 2);
        assert_eq!(break_at(b"a", 1), 0);
        assert!(is_utf16(&[0xFF, 0xFE, b'a', 0]));
        assert!(!is_utf16(&[0xEF, 0xBB, 0xBF, b'a']));
    }

    fn file_with(dir: &TempDir, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn accept_all(_: &[u8]) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn a_change_is_written_verified_and_the_copy_kept_once() {
        let dir = TempDir::new("edit-ok");
        let path = file_with(&dir, "f.pem", b"one\n");
        let copy = dir.path().join("f.pem.orig-x");
        let edited = edit(&path, |b| append(b, b"two", b"\n"), accept_all, Some(&copy));
        assert_eq!(
            edited.result,
            Ok(Outcome::Changed {
                before: b"one\n".to_vec(),
                after: b"one\ntwo\n".to_vec()
            })
        );
        assert_eq!(fs::read(&path).unwrap(), b"one\ntwo\n");
        assert_eq!(fs::read(&copy).unwrap(), b"one\n");
        // A second change never overwrites the copy.
        edit(
            &path,
            |b| append(b, b"three", b"\n"),
            accept_all,
            Some(&copy),
        );
        assert_eq!(fs::read(&copy).unwrap(), b"one\n");
    }

    #[test]
    fn a_missing_file_is_not_created() {
        let dir = TempDir::new("edit-missing");
        let path = dir.path().join("absent.pem");
        let edited = edit(&path, |b| append(b, b"x", b"\n"), accept_all, None);
        assert_eq!(
            edited.result,
            Ok(Outcome::Left("does not exist: not created".to_owned()))
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_change_that_would_not_check_writes_nothing() {
        let dir = TempDir::new("edit-precheck");
        let path = file_with(&dir, "f.pem", b"one\n");
        let edited = edit(
            &path,
            |b| append(b, b"two", b"\n"),
            |_| Err("no".to_owned()),
            None,
        );
        assert!(
            matches!(&edited.result, Err(Failure::Untouched { why, .. }) if why.contains("would not check (no)")),
            "{:?}",
            edited.result
        );
        assert_eq!(fs::read(&path).unwrap(), b"one\n");
    }

    /// A fault between the write and the read-back: the file is found wrong and the previous
    /// bytes are put back.
    #[test]
    fn a_write_found_wrong_is_undone() {
        let dir = TempDir::new("edit-fault");
        for (name, before) in [
            ("lf.pem", &b"keep me\nas I am\n"[..]),
            ("crlf.pem", b"\xEF\xBB\xBFkeep me\r\nas I am"),
        ] {
            let path = file_with(&dir, name, before);
            let corrupt = |file: &mut File| {
                file.seek(SeekFrom::Start(0))?;
                file.write_all(b"XX")
            };
            let edited = edit_with(
                &path,
                |b| append(b, b"added", b"\n"),
                accept_all,
                None,
                corrupt,
            );
            assert_eq!(
                edited.result,
                Err(Failure::Restored(
                    "read back, it is not what was written".to_owned()
                ))
            );
            assert_eq!(fs::read(&path).unwrap(), before, "{name}");

            // An I/O error after the write: the same.
            let failing = |_: &mut File| Err(io::Error::other("disk gone"));
            let edited = edit_with(
                &path,
                |b| append(b, b"added", b"\n"),
                accept_all,
                None,
                failing,
            );
            assert!(
                matches!(&edited.result, Err(Failure::Restored(why)) if why.contains("disk gone")),
                "{:?}",
                edited.result
            );
            assert_eq!(fs::read(&path).unwrap(), before, "{name}");

            // Written right, but the caller's check on what was read back refuses it.
            let checks = std::cell::Cell::new(0);
            let second_refuses = |_: &[u8]| {
                checks.set(checks.get() + 1);
                if checks.get() > 1 {
                    Err("a block went missing".to_owned())
                } else {
                    Ok(())
                }
            };
            let edited = edit(&path, |b| append(b, b"added", b"\n"), second_refuses, None);
            assert!(
                matches!(&edited.result, Err(Failure::Restored(why)) if why.contains("a block went missing")),
                "{:?}",
                edited.result
            );
            assert_eq!(fs::read(&path).unwrap(), before, "{name}");
        }
    }

    #[test]
    fn a_read_only_file_is_changed_and_stays_read_only() {
        let dir = TempDir::new("edit-ro");
        let path = file_with(&dir, "hosts", b"# hosts\n");
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        let edited = edit(&path, |b| append(b, b"line", b"\n"), accept_all, None);
        assert!(
            matches!(edited.result, Ok(Outcome::Changed { .. })),
            "{edited:?}"
        );
        assert_eq!(edited.note, None);
        assert_eq!(fs::read(&path).unwrap(), b"# hosts\nline\n");
        assert!(fs::metadata(&path).unwrap().permissions().readonly());
        let permissions = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, writable(&permissions)).unwrap();
    }
}
