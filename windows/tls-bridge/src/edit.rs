//! Changing a file that is NOT the bridge's own (another program's trusted-roots file, the hosts
//! file) so that it can never be left broken.
//!
//! **In place, not replaced.** An atomic replace (a temporary file beside it, then
//! `ReplaceFileW`, which keeps the file's ACL) needs the right to create files in that folder.
//! For another program's folder that right is too broad — it would let the bridge's service
//! account drop a file (a DLL) beside the program that sells; for `System32\drivers\etc` the
//! same. So the service gets read and write on exactly the one file, nothing on the folder, and
//! the change is made in place, guarded by an intent record in the bridge's OWN closed folder
//! ([`crate::intent`]):
//!
//! 1. **Recovery first.** Before anything is planned, a record left by a change that was cut
//!    short (a crash, a power loss) is settled ([`recover`]): finished if the file is in one of
//!    the bridge's own in-between states, dropped if the change never began or was done, set
//!    aside untouched (and said loudly) if somebody else changed the file meanwhile.
//! 2. **Read and decide, sharing the file.** The file is read with normal sharing and the caller
//!    decides. When nothing is to be changed (the usual case of the 10-minute check) the file is
//!    never opened for writing and its read-only mark is never touched.
//! 3. **The record, then the change.** For a change: the record (path, read-only mark, content
//!    before, planned write) is written and flushed; then the read-only mark is taken off; then
//!    the file is opened for reading and writing with NO sharing (Windows share mode 0 — the
//!    other program cannot read a half-written file; it gets "in use" for those milliseconds)
//!    and read again under that lock (changed meanwhile → decided again, record rewritten).
//! 4. **Checked before, verified after.** The intended content is checked before anything is
//!    written; the write is `keep` bytes left as they are + a new `tail` + a cut to length
//!    (adding is an append; taking our block out is a cut — of everything after it when the
//!    owner added something after ours); the file is read back and must be byte-identical to the
//!    intended content and pass the caller's check, or the previous bytes are written back and
//!    checked ([`Failure::Restored`]). Only if that fails too is the file reported possibly
//!    broken ([`Failure::Broken`]); the record then stays, holding its previous content.
//! 5. **The mark back, the record emptied** — in that order.
//!
//! A file that is a link (a reparse point) is never followed. A file another program holds open
//! is tried again for a short while.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use crate::intent::{self, Record, Slot};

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
    /// broken. The intent record stays.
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
                 BROKEN. The bridge's intent record keeps its content from before and the bridge \
                 tries to finish at its next check"
            ),
        }
    }
}

/// What to do with the bytes seen.
type Decide<'a> = &'a dyn Fn(&[u8]) -> Decision;
/// Is `after` (the second) acceptable as the change of `before` (the first)?
type Check<'a> = &'a dyn Fn(&[u8], &[u8]) -> Result<(), String>;

/// The result of [`edit`], and notes (a finished interrupted change, the read-only mark, the
/// untouched copy).
#[derive(Debug)]
pub struct Edited {
    pub result: Result<Outcome, Failure>,
    pub note: Option<String>,
}

#[cfg(test)]
thread_local! {
    /// The tests' view of what the editor did to a file: opened it for writing, changed its
    /// read-only mark.
    pub(crate) static WRITE_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static MARK_CHANGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Is it a link (on Windows any reparse point: symbolic link, junction, …)? Never followed.
fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// The read-only mark set or taken off.
fn set_mark(path: &Path, read_only: bool) -> io::Result<()> {
    #[cfg(test)]
    MARK_CHANGES.with(|n| n.set(n.get() + 1));
    let permissions = fs::metadata(path)?.permissions();
    if read_only {
        let mut marked = permissions;
        marked.set_readonly(true);
        fs::set_permissions(path, marked)
    } else {
        fs::set_permissions(path, writable(&permissions))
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

fn is_read_only(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.permissions().readonly())
}

fn untouched(what: &str, e: &io::Error) -> Failure {
    Failure::Untouched {
        why: format!("{what}: {e}"),
        denied: e.kind() == io::ErrorKind::PermissionDenied,
    }
}

/// Opened read + write, not shared, tried again while another program holds it.
fn open_exclusive(path: &Path) -> io::Result<File> {
    #[cfg(test)]
    WRITE_OPENS.with(|n| n.set(n.get() + 1));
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

/// `bytes[keep..]` replaced by `tail`, the file cut to length, flushed to the disk. The same
/// call again from any state it was interrupted in ends in the same content.
fn write_tail(file: &mut File, keep: usize, tail: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(keep as u64))?;
    file.write_all(tail)?;
    file.set_len((keep + tail.len()) as u64)?;
    file.sync_all()
}

/// Settles a record left by a change that was cut short (see [`crate::intent`]). What happened,
/// for the journal; `None` when there was no record.
pub fn recover(slot: &Slot) -> Option<String> {
    let record = match slot.read() {
        Ok(None) => return None,
        Ok(Some(record)) => record,
        Err(why) => {
            // Written and flushed before the file is touched: one that does not read whole was
            // being written when the process died, before any change began.
            let _ = slot.clear();
            return Some(format!(
                "an unfinished intent record {} was dropped ({why}): it was still being written, \
                 so no change had begun",
                slot.file.display()
            ));
        }
    };
    let name = record.path.display().to_string();
    let linked = fs::symlink_metadata(&record.path).map(|m| is_link(&m));
    let current = match (linked, fs::read(&record.path)) {
        (Ok(true), _) => {
            return Some(set_aside(slot, &name, "it is now a link (reparse point)"));
        }
        (_, Err(e)) if e.kind() == io::ErrorKind::NotFound => {
            return Some(set_aside(slot, &name, "the file is gone"));
        }
        (_, Err(e)) => {
            return Some(format!(
                "{name}: a change of the bridge's was cut short and the file cannot be read now \
                 ({e}); the record stays and it is tried again at the next check"
            ));
        }
        (_, Ok(bytes)) => bytes,
    };
    let state = intent::classify(&current, &record);
    match state {
        intent::State::Done | intent::State::NotStarted => {
            let mark = mark_note(&record);
            let _ = slot.clear();
            Some(format!(
                "{name}: a change of the bridge's was cut short after it was {}; nothing to do{mark}",
                if state == intent::State::Done {
                    "complete"
                } else {
                    "planned, before it began"
                }
            ))
        }
        intent::State::Torn => match finish(&record) {
            Ok(()) => {
                let mark = mark_note(&record);
                let _ = slot.clear();
                Some(format!(
                    "{name}: a change of the bridge's was cut short half-way; it was FINISHED now \
                     (the same write again, read back and verified){mark}"
                ))
            }
            Err(why) => Some(format!(
                "{name}: a change of the bridge's was cut short half-way and could NOT be finished \
                 now ({why}); the record {} keeps the content from before and it is tried again \
                 at the next check",
                slot.file.display()
            )),
        },
        intent::State::Foreign => Some(set_aside(
            slot,
            &name,
            "the file was changed by somebody else after the bridge's change was cut short",
        )),
    }
}

fn set_aside(slot: &Slot, name: &str, why: &str) -> String {
    match slot.set_aside() {
        Ok(aside) => format!(
            "ATTENTION {name}: {why}. NOTHING was touched; the bridge's intent record (with the \
             file's content from before its change) is kept for a person at {}",
            aside.display()
        ),
        Err(e) => format!(
            "ATTENTION {name}: {why}. NOTHING was touched; the intent record {} could not be set \
             aside ({e}) and stays",
            slot.file.display()
        ),
    }
}

/// The read-only mark back if the record says the file had it (and it is off): put back or not.
fn put_mark_back(record: &Record) -> Result<bool, String> {
    if !record.read_only || is_read_only(&record.path) {
        return Ok(false);
    }
    set_mark(&record.path, true)
        .map(|()| true)
        .map_err(|e| format!("its read-only mark could NOT be put back ({e}): it is writable now"))
}

/// [`put_mark_back`] after a crash, for the journal.
fn mark_note(record: &Record) -> String {
    match put_mark_back(record) {
        Ok(true) => "; its read-only mark was put back".to_owned(),
        Ok(false) => String::new(),
        Err(why) => format!("; {why}"),
    }
}

/// The interrupted write made again, under the lock, verified.
fn finish(record: &Record) -> Result<(), String> {
    if is_read_only(&record.path) {
        set_mark(&record.path, false).map_err(|e| format!("the read-only mark: {e}"))?;
    }
    let mut file = open_exclusive(&record.path).map_err(|e| e.to_string())?;
    let now = read_all(&mut file).map_err(|e| e.to_string())?;
    match intent::classify(&now, record) {
        intent::State::Done => return Ok(()),
        intent::State::Torn | intent::State::NotStarted => {}
        intent::State::Foreign => return Err("it changed meanwhile".to_owned()),
    }
    write_tail(&mut file, record.keep, &record.tail).map_err(|e| e.to_string())?;
    let after = read_all(&mut file).map_err(|e| e.to_string())?;
    if after == record.after() {
        Ok(())
    } else {
        Err("read back, it is not the planned content".to_owned())
    }
}

/// Changes `path` in place as `decide` says (see the module): `check(before, after)` must accept
/// the intended content before anything is written and the content read back after;
/// `before_change` is called once, with the content, right before the first byte is written (to
/// keep an untouched copy; its note is passed on). A file that does not exist is left alone.
pub fn edit(
    path: &Path,
    slot: &Slot,
    decide: impl Fn(&[u8]) -> Decision,
    check: impl Fn(&[u8], &[u8]) -> Result<(), String>,
    before_change: impl FnOnce(&[u8]) -> Option<String>,
) -> Edited {
    edit_with(path, slot, decide, check, before_change, |_| Ok(()))
}

/// [`edit`] with a hook between the write and the read-back (the tests' fault seam).
pub(crate) fn edit_with(
    path: &Path,
    slot: &Slot,
    decide: impl Fn(&[u8]) -> Decision,
    check: impl Fn(&[u8], &[u8]) -> Result<(), String>,
    before_change: impl FnOnce(&[u8]) -> Option<String>,
    after_write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Edited {
    let mut notes: Vec<String> = recover(slot).into_iter().collect();
    let result = plan_and_change(
        path,
        slot,
        &decide,
        &check,
        before_change,
        after_write,
        &mut notes,
    );
    Edited {
        result,
        note: (!notes.is_empty()).then(|| notes.join("; ")),
    }
}

fn plan_and_change(
    path: &Path,
    slot: &Slot,
    decide: Decide<'_>,
    check: Check<'_>,
    before_change: impl FnOnce(&[u8]) -> Option<String>,
    after_write: impl FnOnce(&mut File) -> io::Result<()>,
    notes: &mut Vec<String>,
) -> Result<Outcome, Failure> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Outcome::Left("does not exist: not created".to_owned()));
        }
        Err(e) => return Err(untouched("cannot look at it", &e)),
        Ok(m) if is_link(&m) => {
            return Err(Failure::Untouched {
                why: "it is a link (a reparse point): never followed, not touched".to_owned(),
                denied: false,
            });
        }
        Ok(m) if !m.is_file() => return Ok(Outcome::Left("not a file: not touched".to_owned())),
        Ok(_) => {}
    }
    // Read with normal sharing and decide: nothing is opened for writing, no mark is touched,
    // unless a change is needed.
    let seen = fs::read(path).map_err(|e| untouched("cannot read it", &e))?;
    let (keep, tail) = match decide(&seen) {
        Decision::Leave(why) => return Ok(Outcome::Left(why)),
        Decision::Change { keep, tail } => (keep, tail),
    };
    let mut record = planned(path, &seen, keep, tail, is_read_only(path), check)?;
    slot.write(&record).map_err(|why| Failure::Untouched {
        why: format!("cannot write the intent record ({why}); without it no change is made"),
        denied: false,
    })?;
    if record.read_only {
        if let Err(e) = set_mark(path, false) {
            let _ = slot.clear();
            return Err(untouched(
                "it is read-only and the mark cannot be taken off",
                &e,
            ));
        }
    }
    let result = locked_change(
        path,
        slot,
        &mut record,
        decide,
        check,
        before_change,
        after_write,
        notes,
    );
    if let Err(why) = put_mark_back(&record) {
        notes.push(why);
    }
    if !matches!(result, Err(Failure::Broken(_))) {
        let _ = slot.clear();
    }
    result
}

/// The record of a change, after checking the content it would make.
fn planned(
    path: &Path,
    before: &[u8],
    keep: usize,
    tail: Vec<u8>,
    read_only: bool,
    check: Check<'_>,
) -> Result<Record, Failure> {
    if keep > before.len() {
        return Err(Failure::Untouched {
            why: format!("internal: keep {keep} > {} bytes", before.len()),
            denied: false,
        });
    }
    let record = Record {
        path: path.to_path_buf(),
        read_only,
        before: before.to_vec(),
        keep,
        tail,
    };
    if let Err(why) = check(before, &record.after()) {
        return Err(Failure::Untouched {
            why: format!("the change would not check ({why})"),
            denied: false,
        });
    }
    Ok(record)
}

#[allow(clippy::too_many_arguments)]
fn locked_change(
    path: &Path,
    slot: &Slot,
    record: &mut Record,
    decide: Decide<'_>,
    check: Check<'_>,
    before_change: impl FnOnce(&[u8]) -> Option<String>,
    after_write: impl FnOnce(&mut File) -> io::Result<()>,
    notes: &mut Vec<String>,
) -> Result<Outcome, Failure> {
    let mut file = open_exclusive(path).map_err(|e| untouched("cannot open it for writing", &e))?;
    let now = read_all(&mut file).map_err(|e| untouched("cannot read it", &e))?;
    if now != record.before {
        // Changed between the shared read and the lock: decided again on what is there now.
        let (keep, tail) = match decide(&now) {
            Decision::Leave(why) => return Ok(Outcome::Left(why)),
            Decision::Change { keep, tail } => (keep, tail),
        };
        let read_only = record.read_only;
        *record = planned(path, &now, keep, tail, read_only, check)?;
        slot.write(record).map_err(|why| Failure::Untouched {
            why: format!("cannot write the intent record ({why}); without it no change is made"),
            denied: false,
        })?;
    }
    notes.extend(before_change(&record.before));
    let before = record.before.clone();
    let (keep, intended) = (record.keep, record.after());
    let written = write_tail(&mut file, keep, &record.tail)
        .and_then(|()| after_write(&mut file))
        .and_then(|()| read_all(&mut file));
    let problem = match written {
        Err(e) => format!("writing it failed: {e}"),
        Ok(after) if after != intended => "read back, it is not what was written".to_owned(),
        Ok(after) => match check(&before, &after) {
            Err(why) => format!("read back, it does not check ({why})"),
            Ok(()) => return Ok(Outcome::Changed { before, after }),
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

/// The file's last line break as it is — `\r\n`, `\n` or a lone `\r`; `default` when it has
/// none.
pub fn line_ending<'a>(bytes: &[u8], default: &'a [u8]) -> &'a [u8] {
    match bytes.iter().rposition(|&b| b == b'\n' || b == b'\r') {
        Some(at) if bytes[at] == b'\n' && at > 0 && bytes[at - 1] == b'\r' => b"\r\n",
        Some(at) if bytes[at] == b'\n' => b"\n",
        Some(_) => b"\r",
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
    use crate::intent::tests::torn_states;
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
        assert_eq!(line_ending(b"a\rb\r", b"\n"), b"\r");
        assert_eq!(line_ending(b"a\r\nb\r", b"\n"), b"\r");
        assert_eq!(break_before(b"a\r\nb", 3), 2);
        assert_eq!(break_before(b"a\nb", 2), 1);
        assert_eq!(break_before(b"ab", 1), 0);
        assert_eq!(break_at(b"a\r\n", 1), 2);
        assert_eq!(break_at(b"a", 1), 0);
        assert!(is_utf16(&[0xFF, 0xFE, b'a', 0]));
        assert!(!is_utf16(&[0xEF, 0xBB, 0xBF, b'a']));
    }

    pub(crate) struct Scene {
        pub dir: TempDir,
        pub slot: Slot,
    }

    pub(crate) fn scene(tag: &str) -> Scene {
        let dir = TempDir::new(tag);
        let slot = Slot::new(&dir.path().join("state"), "test");
        Scene { dir, slot }
    }

    fn file_with(scene: &Scene, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = scene.dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn accept_all(_: &[u8], _: &[u8]) -> Result<(), String> {
        Ok(())
    }

    fn no_copy(_: &[u8]) -> Option<String> {
        None
    }

    #[test]
    fn a_change_is_written_verified_and_leaves_no_record() {
        let s = scene("edit-ok");
        let path = file_with(&s, "f.pem", b"one\n");
        // While the file is being written, its intent record is on the disk.
        let during = std::cell::RefCell::new(None);
        let edited = edit_with(
            &path,
            &s.slot,
            |b| append(b, b"two", b"\n"),
            accept_all,
            no_copy,
            |_| {
                *during.borrow_mut() = Some(s.slot.read());
                Ok(())
            },
        );
        let record = during.into_inner().expect("the write did not happen");
        assert_eq!(
            record,
            Ok(Some(Record {
                path: path.clone(),
                read_only: false,
                before: b"one\n".to_vec(),
                keep: 4,
                tail: b"two\n".to_vec(),
            })),
            "no intent record during the write"
        );
        assert_eq!(
            edited.result,
            Ok(Outcome::Changed {
                before: b"one\n".to_vec(),
                after: b"one\ntwo\n".to_vec()
            })
        );
        assert_eq!(fs::read(&path).unwrap(), b"one\ntwo\n");
        assert_eq!(s.slot.read(), Ok(None), "the record was not emptied");
    }

    #[test]
    fn a_missing_file_is_not_created() {
        let s = scene("edit-missing");
        let path = s.dir.path().join("absent.pem");
        let edited = edit(
            &path,
            &s.slot,
            |b| append(b, b"x", b"\n"),
            accept_all,
            no_copy,
        );
        assert_eq!(
            edited.result,
            Ok(Outcome::Left("does not exist: not created".to_owned()))
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_change_that_would_not_check_writes_nothing() {
        let s = scene("edit-precheck");
        let path = file_with(&s, "f.pem", b"one\n");
        let edited = edit(
            &path,
            &s.slot,
            |b| append(b, b"two", b"\n"),
            |_, _| Err("no".to_owned()),
            no_copy,
        );
        assert!(
            matches!(&edited.result, Err(Failure::Untouched { why, .. }) if why.contains("would not check (no)")),
            "{:?}",
            edited.result
        );
        assert_eq!(fs::read(&path).unwrap(), b"one\n");
    }

    /// F4: when nothing is to change (the 10-minute check), the file is read with normal sharing
    /// only: never opened for writing, its read-only mark never touched.
    #[test]
    fn an_unchanged_file_is_never_opened_for_writing_nor_its_mark_touched() {
        let s = scene("edit-unchanged");
        let path = file_with(&s, "hosts", b"# hosts\n");
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        #[cfg(unix)]
        let changed_at = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&path).unwrap().ctime_nsec()
        };
        WRITE_OPENS.with(|n| n.set(0));
        MARK_CHANGES.with(|n| n.set(0));
        let edited = edit(
            &path,
            &s.slot,
            |_| Decision::Leave("already there".to_owned()),
            accept_all,
            no_copy,
        );
        assert_eq!(edited.result, Ok(Outcome::Left("already there".to_owned())));
        assert_eq!(
            WRITE_OPENS.with(std::cell::Cell::get),
            0,
            "opened for writing"
        );
        assert_eq!(
            MARK_CHANGES.with(std::cell::Cell::get),
            0,
            "the mark was touched"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&path).unwrap().ctime_nsec(), changed_at);
        }
        assert!(fs::metadata(&path).unwrap().permissions().readonly());
        assert!(!s.slot.file.exists(), "a record was written for no change");
        let permissions = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, writable(&permissions)).unwrap();
    }

    /// A fault between the write and the read-back: the file is found wrong and the previous
    /// bytes are put back.
    #[test]
    fn a_write_found_wrong_is_undone() {
        let s = scene("edit-fault");
        for (name, before) in [
            ("lf.pem", &b"keep me\nas I am\n"[..]),
            ("crlf.pem", b"\xEF\xBB\xBFkeep me\r\nas I am"),
        ] {
            let path = file_with(&s, name, before);
            let corrupt = |file: &mut File| {
                file.seek(SeekFrom::Start(0))?;
                file.write_all(b"XX")
            };
            let edited = edit_with(
                &path,
                &s.slot,
                |b| append(b, b"added", b"\n"),
                accept_all,
                no_copy,
                corrupt,
            );
            assert_eq!(
                edited.result,
                Err(Failure::Restored(
                    "read back, it is not what was written".to_owned()
                ))
            );
            assert_eq!(fs::read(&path).unwrap(), before, "{name}");

            let failing = |_: &mut File| Err(io::Error::other("disk gone"));
            let edited = edit_with(
                &path,
                &s.slot,
                |b| append(b, b"added", b"\n"),
                accept_all,
                no_copy,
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
            let second_refuses = |_: &[u8], _: &[u8]| {
                checks.set(checks.get() + 1);
                if checks.get() > 1 {
                    Err("a block went missing".to_owned())
                } else {
                    Ok(())
                }
            };
            let edited = edit(
                &path,
                &s.slot,
                |b| append(b, b"added", b"\n"),
                second_refuses,
                no_copy,
            );
            assert!(
                matches!(&edited.result, Err(Failure::Restored(why)) if why.contains("a block went missing")),
                "{:?}",
                edited.result
            );
            assert_eq!(fs::read(&path).unwrap(), before, "{name}");
            assert_eq!(s.slot.read(), Ok(None));
        }
    }

    #[test]
    fn a_read_only_file_is_changed_and_stays_read_only() {
        let s = scene("edit-ro");
        let path = file_with(&s, "hosts", b"# hosts\n");
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        let edited = edit(
            &path,
            &s.slot,
            |b| append(b, b"line", b"\n"),
            accept_all,
            no_copy,
        );
        assert!(
            matches!(edited.result, Ok(Outcome::Changed { .. })),
            "{edited:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"# hosts\nline\n");
        assert!(fs::metadata(&path).unwrap().permissions().readonly());
        let permissions = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, writable(&permissions)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_never_followed() {
        let s = scene("edit-link");
        let target = file_with(&s, "real.pem", b"one\n");
        let link = s.dir.path().join("link.pem");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let edited = edit(
            &link,
            &s.slot,
            |b| append(b, b"two", b"\n"),
            accept_all,
            no_copy,
        );
        assert!(
            matches!(&edited.result, Err(Failure::Untouched { why, .. }) if why.contains("reparse point")),
            "{edited:?}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"one\n");
    }

    /// The record of a change cut short, as a crash would leave it: the record written and the
    /// file in `state`.
    fn crashed(s: &Scene, name: &str, record: &Record, state: &[u8]) -> std::path::PathBuf {
        let path = file_with(s, name, state);
        let mut record = record.clone();
        record.path = path.clone();
        s.slot.write(&record).unwrap();
        path
    }

    fn record(before: &[u8], decision: Decision) -> Record {
        let Decision::Change { keep, tail } = decision else {
            panic!("no change")
        };
        Record {
            path: Default::default(),
            read_only: false,
            before: before.to_vec(),
            keep,
            tail,
        }
    }

    /// F2/F3: every state a cut-short append or middle cut can leave is finished at the next
    /// edit (the planned content, verified); a crash right after the record was flushed (the
    /// file untouched) only drops the record; somebody else's change is left alone and the
    /// record set aside.
    #[test]
    fn a_change_cut_short_is_finished_at_the_next_edit() {
        let s = scene("edit-recover");
        let block = b"-----BEGIN OURS-----\nAAAA\n-----END OURS-----";
        let mut cases: Vec<Record> = Vec::new();
        for (before, eol) in [
            (&b"root\n"[..], &b"\n"[..]),
            (b"root\r\n", b"\r\n"),
            (b"root", b"\n"),
            (b"root", b"\r\n"),
        ] {
            // An append, and the cut of our block out of the middle (the owner's after ours).
            let piece: Vec<u8> = block.split(|&b| b == b'\n').collect::<Vec<_>>().join(eol);
            cases.push(record(before, append(before, &piece, eol)));
            let with_ours = apply(before, append(before, &piece, eol));
            let mut grown = with_ours.clone();
            if !grown.ends_with(b"\n") {
                grown.extend_from_slice(eol);
            }
            grown.extend_from_slice(b"theirs");
            grown.extend_from_slice(eol);
            let start = grown.windows(5).position(|w| w == b"-----").unwrap();
            let end = start + piece.len();
            cases.push(record(
                &grown,
                cut(&grown, &[whole_line_span(&grown, start, end)]),
            ));
        }
        let mut n = 0;
        for r in &cases {
            let after = r.after();
            for state in std::iter::once(r.before.clone()).chain(torn_states(r)) {
                n += 1;
                let name = format!("f{n}");
                let path = crashed(&s, &name, r, &state);
                // The next edit of that file: nothing more to do once the change is finished.
                let edited = edit(
                    &path,
                    &s.slot,
                    |_| Decision::Leave("nothing more".to_owned()),
                    accept_all,
                    no_copy,
                );
                let want = if state == r.before { &r.before } else { &after };
                assert_eq!(&fs::read(&path).unwrap(), want, "{state:?} of {r:?}");
                assert_eq!(s.slot.read(), Ok(None), "{state:?}");
                let note = edited.note.unwrap_or_default();
                if state == r.before {
                    assert!(note.contains("before it began"), "{note}");
                } else {
                    assert!(note.contains("FINISHED"), "{note}");
                }
            }
        }
        // Somebody else changed it meanwhile: not touched, the record kept aside.
        let r = &cases[0];
        let theirs = b"root\nsomebody else's line\n".to_vec();
        let path = crashed(&s, "foreign", r, &theirs);
        let edited = edit(
            &path,
            &s.slot,
            |_| Decision::Leave("x".into()),
            accept_all,
            no_copy,
        );
        assert_eq!(fs::read(&path).unwrap(), theirs);
        let note = edited.note.unwrap_or_default();
        assert!(
            note.contains("ATTENTION") && note.contains("NOTHING was touched"),
            "{note}"
        );
        assert_eq!(s.slot.read(), Ok(None));
        let kept: Vec<_> = fs::read_dir(s.slot.file.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".kept-"))
            .collect();
        assert_eq!(kept.len(), 1);
    }

    /// F7: a crash after the read-only mark was taken off: the record says the file had it, and
    /// recovery puts it back.
    #[test]
    fn the_read_only_mark_comes_back_after_a_crash() {
        let s = scene("edit-mark");
        let r = Record {
            path: Default::default(),
            read_only: true,
            before: b"# hosts\n".to_vec(),
            keep: 8,
            tail: b"line\n".to_vec(),
        };
        // Cut short half-way, the mark off.
        let path = crashed(&s, "hosts", &r, b"# hosts\nli");
        let edited = edit(
            &path,
            &s.slot,
            |_| Decision::Leave("x".into()),
            accept_all,
            no_copy,
        );
        assert_eq!(fs::read(&path).unwrap(), b"# hosts\nline\n");
        assert!(fs::metadata(&path).unwrap().permissions().readonly());
        assert!(edited
            .note
            .unwrap_or_default()
            .contains("read-only mark was put back"));
        let permissions = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, writable(&permissions)).unwrap();
    }

    #[test]
    fn a_record_that_was_being_written_is_dropped() {
        let s = scene("edit-halfrecord");
        let path = file_with(&s, "f.pem", b"one\n");
        fs::create_dir_all(s.slot.file.parent().unwrap()).unwrap();
        fs::write(&s.slot.file, b"tls-bridge-intent 1\npath ").unwrap();
        let edited = edit(
            &path,
            &s.slot,
            |b| append(b, b"two", b"\n"),
            accept_all,
            no_copy,
        );
        assert!(matches!(edited.result, Ok(Outcome::Changed { .. })));
        assert!(edited.note.unwrap_or_default().contains("was dropped"));
        assert_eq!(fs::read(&path).unwrap(), b"one\ntwo\n");
    }
}
