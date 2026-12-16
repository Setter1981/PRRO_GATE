//! The intent record: what an in-place change of a file that is not the bridge's own is about to
//! do — written and flushed in the bridge's own closed folder (`<dir>\state`) BEFORE the first
//! byte of that file is touched (and before its read-only mark is taken off), and emptied only
//! after the change was read back and verified and the mark is back.
//!
//! It holds the file's path, whether it was read-only, its full content before the change, and
//! the planned write (`keep` bytes left as they are, then `tail`, then the file cut to that
//! length). With it, a change cut short by a crash or a power loss is recognised and finished at
//! the next start, periodic check, stop or uninstall, before anything else is planned
//! ([`crate::edit::recover`]):
//!
//! * the file equals the planned content → done;
//! * it equals the content before → the change never began;
//! * it is exactly one of the states the bridge's own write sequence passes through
//!   ([`classify`]: the first k bytes of the tail written, the rest as before; the same cut to
//!   the planned length early; or, for an append, the written bytes followed by zeros where the
//!   file was already extended) → the same write is made again (seek, tail, cut — every state on
//!   the way is again one of these), read back, verified;
//! * anything else → somebody else changed the file meanwhile: nothing is touched, the record is
//!   set aside for a person and the journal says so.
//!
//! A record is "present" when its file is not empty; it is emptied (not deleted) when done, so
//! its directory entry stays. One that does not read whole was being written when the process
//! died — before any change began — and is dropped.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const MAGIC: &str = "tls-bridge-intent 1";
const END: &[u8] = b"end\n";

/// One planned in-place change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub path: PathBuf,
    /// The file carried the read-only mark (taken off for the change, put back after).
    pub read_only: bool,
    pub before: Vec<u8>,
    pub keep: usize,
    pub tail: Vec<u8>,
}

impl Record {
    /// The planned content.
    pub fn after(&self) -> Vec<u8> {
        [&self.before[..self.keep], &self.tail[..]].concat()
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let path = self
            .path
            .to_str()
            .filter(|p| !p.contains('\n'))
            .ok_or_else(|| format!("{}: not a usable path", self.path.display()))?;
        let mut out = format!(
            "{MAGIC}\npath {path}\nread_only {}\nbefore {}\nkeep {}\ntail {}\n\n",
            u8::from(self.read_only),
            self.before.len(),
            self.keep,
            self.tail.len()
        )
        .into_bytes();
        out.extend_from_slice(&self.before);
        out.extend_from_slice(&self.tail);
        out.extend_from_slice(END);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let split = bytes
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or("no header")?;
        let header = std::str::from_utf8(&bytes[..split]).map_err(|_| "header not text")?;
        let mut lines = header.lines();
        if lines.next() != Some(MAGIC) {
            return Err("not an intent record".to_owned());
        }
        let mut field = |name: &str| -> Result<String, String> {
            let line = lines.next().ok_or_else(|| format!("no {name}"))?;
            line.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix(' '))
                .map(str::to_owned)
                .ok_or_else(|| format!("no {name}"))
        };
        let number = |text: String, name: &str| {
            text.parse::<usize>()
                .map_err(|_| format!("bad {name}: {text}"))
        };
        let path = PathBuf::from(field("path")?);
        let read_only = field("read_only")? == "1";
        let before_len = number(field("before")?, "before")?;
        let keep = number(field("keep")?, "keep")?;
        let tail_len = number(field("tail")?, "tail")?;
        let body = &bytes[split + 2..];
        if body.len() != before_len + tail_len + END.len() || !body.ends_with(END) {
            return Err("cut short (it was being written)".to_owned());
        }
        if keep > before_len {
            return Err("keep beyond the content".to_owned());
        }
        Ok(Self {
            path,
            read_only,
            before: body[..before_len].to_vec(),
            keep,
            tail: body[before_len..before_len + tail_len].to_vec(),
        })
    }
}

/// Where the record of one file (the trusted-roots file, the hosts file) lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub file: PathBuf,
}

impl Slot {
    pub fn new(state_dir: &Path, kind: &str) -> Self {
        Self {
            file: state_dir.join(format!("{kind}.intent")),
        }
    }

    /// The record, if one is present (an empty or missing file: none).
    pub fn read(&self) -> Result<Option<Record>, String> {
        match fs::read(&self.file) {
            Ok(bytes) if bytes.is_empty() => Ok(None),
            Ok(bytes) => Record::decode(&bytes).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", self.file.display())),
        }
    }

    /// Writes the record and flushes it to the disk before returning.
    pub fn write(&self, record: &Record) -> Result<(), String> {
        let bytes = record.encode()?;
        let fail = |e: io::Error| format!("{}: {e}", self.file.display());
        if let Some(dir) = self.file.parent() {
            fs::create_dir_all(dir).map_err(fail)?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&self.file)
            .map_err(fail)?;
        file.write_all(&bytes).map_err(fail)?;
        file.sync_all().map_err(fail)?;
        sync_dir(&self.file);
        Ok(())
    }

    /// No record any more: the file is emptied and flushed (its entry stays).
    pub fn clear(&self) -> Result<(), String> {
        let fail = |e: io::Error| format!("{}: {e}", self.file.display());
        match OpenOptions::new().write(true).open(&self.file) {
            Ok(file) => file.set_len(0).and_then(|()| file.sync_all()).map_err(fail),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(fail(e)),
        }
    }

    /// The record kept for a person, under a name of its own; the slot is then free.
    pub fn set_aside(&self) -> Result<PathBuf, String> {
        let stamp = crate::clock::utc_now().replace([':', '.'], "-");
        let mut name = self.file.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".kept-{stamp}"));
        let aside = self.file.with_file_name(name);
        fs::copy(&self.file, &aside).map_err(|e| format!("{}: {e}", aside.display()))?;
        if let Ok(file) = File::open(&aside) {
            let _ = file.sync_all();
        }
        self.clear()?;
        Ok(aside)
    }
}

/// On Unix the directory entry of a new file is flushed with the directory (Windows has no such
/// call for a folder; NTFS journals the entry).
fn sync_dir(file: &Path) {
    #[cfg(unix)]
    if let Some(dir) = file.parent() {
        if let Ok(dir) = File::open(dir) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = file;
}

/// What a file is, measured against a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The planned content.
    Done,
    /// The content before: the change never began.
    NotStarted,
    /// One of the states the bridge's own write passes through: finished by writing again.
    Torn,
    /// Anything else: somebody else changed it.
    Foreign,
}

/// Is `slice` exactly the pieces one after the other?
fn is_concat(slice: &[u8], pieces: &[&[u8]]) -> bool {
    let mut at = 0;
    for piece in pieces {
        let end = at + piece.len();
        if slice.get(at..end) != Some(*piece) {
            return false;
        }
        at = end;
    }
    at == slice.len()
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// Where `current` stands against `record` (see [`State`]). The bridge's write is: from offset
/// `keep`, the tail's bytes in order, then the file cut (or grown) to `keep + tail.len()`. The
/// states it can leave behind, for some `k` bytes of the tail already on the disk:
///
/// * `before[..keep] + tail[..k] + before[keep+k..]` — the rest as it was (the file as long as
///   before, or as long as what was written when that is longer);
/// * the same, already cut to the planned length;
/// * for a write past the old end: `before + tail[..k]` followed by zeros, the file extended
///   further than its data reached, no longer than planned.
pub fn classify(current: &[u8], record: &Record) -> State {
    let Record {
        before, keep, tail, ..
    } = record;
    let keep = *keep;
    let planned = keep + tail.len();
    if is_concat(current, &[&before[..keep], tail]) {
        return State::Done;
    }
    if current == before.as_slice() {
        return State::NotStarted;
    }
    if current.get(..keep) != Some(&before[..keep]) {
        return State::Foreign;
    }
    let written_max = common_prefix(&current[keep..], tail);
    for k in 0..=written_max {
        let written = &tail[..k];
        let rest = before.get(keep + k..).unwrap_or(&[]);
        // The rest as it was.
        if is_concat(current, &[&before[..keep], written, rest]) {
            return State::Torn;
        }
        // Cut to the planned length before all the data reached the disk.
        if planned < before.len() && keep + k <= planned {
            let rest = &before[keep + k..planned];
            if is_concat(current, &[&before[..keep], written, rest]) {
                return State::Torn;
            }
        }
        // Extended past the old end, the data not all there: zeros.
        if keep + k >= before.len() && current.len() > keep + k && current.len() <= planned {
            let zeros = &current[keep + k..];
            if zeros.iter().all(|&b| b == 0) && current[keep..keep + k] == *written {
                return State::Torn;
            }
        }
    }
    State::Foreign
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tests::TempDir;

    fn record(before: &[u8], keep: usize, tail: &[u8]) -> Record {
        Record {
            path: PathBuf::from("roots.pem"),
            read_only: false,
            before: before.to_vec(),
            keep,
            tail: tail.to_vec(),
        }
    }

    /// Every state the write sequence can leave behind (see [`classify`]).
    pub(crate) fn torn_states(r: &Record) -> Vec<Vec<u8>> {
        let planned = r.keep + r.tail.len();
        let mut states = Vec::new();
        for k in 0..=r.tail.len() {
            let mut written = r.before[..r.keep].to_vec();
            written.extend_from_slice(&r.tail[..k]);
            let mut as_was = written.clone();
            as_was.extend_from_slice(r.before.get(r.keep + k..).unwrap_or(&[]));
            states.push(as_was.clone());
            if planned < as_was.len() {
                states.push(as_was[..planned].to_vec());
            }
            if r.keep + k >= r.before.len() {
                for zeros in 1..=planned.saturating_sub(r.keep + k) {
                    let mut grown = written.clone();
                    grown.resize(written.len() + zeros, 0);
                    states.push(grown);
                }
            }
        }
        let after = r.after();
        states.retain(|s| *s != r.before && *s != after);
        states
    }

    #[test]
    fn a_record_reads_back_as_it_was_written_and_a_cut_one_does_not() {
        let dir = TempDir::new("intent-slot");
        let slot = Slot::new(&dir.path().join("state"), "trust");
        assert_eq!(slot.read(), Ok(None));
        let r = Record {
            path: PathBuf::from("C:\\Vendor\\roots dir\\roots.pem"),
            read_only: true,
            before: b"-----BEGIN\r\n\x00\xff bytes\n".to_vec(),
            keep: 5,
            tail: b"new tail\n".to_vec(),
        };
        slot.write(&r).unwrap();
        assert_eq!(slot.read(), Ok(Some(r.clone())));
        // Cut short at every length: never taken for a record.
        let whole = fs::read(&slot.file).unwrap();
        for cut in 1..whole.len() {
            assert!(Record::decode(&whole[..cut]).is_err(), "cut at {cut}");
        }
        slot.clear().unwrap();
        assert_eq!(slot.read(), Ok(None));
        assert!(slot.file.exists(), "the entry stays");
        slot.write(&r).unwrap();
        let aside = slot.set_aside().unwrap();
        assert_eq!(slot.read(), Ok(None));
        assert_eq!(Record::decode(&fs::read(&aside).unwrap()), Ok(r));
    }

    #[test]
    fn every_state_of_an_append_or_a_cut_is_known_and_anything_else_is_not() {
        let cases = [
            // An append (keep = the old length), LF / CRLF, with and without a final newline.
            record(b"root one\n", 9, b"OUR BLOCK\nLINE\n"),
            record(b"root one\r\n", 10, b"OUR BLOCK\r\nLINE\r\n"),
            record(b"root one", 8, b"\nOUR BLOCK\nLINE"),
            record(b"root one", 8, b"\r\nOUR BLOCK\r\nLINE"),
            // A cut in the middle: our block, then the owner's (the tail is what follows ours).
            record(b"a\nOURS\nOURS\nb\nc\n", 2, b"b\nc\n"),
            record(b"a\r\nOURS\r\nb\r\nc", 3, b"b\r\nc"),
            // A cut at the end: a pure truncation.
            record(b"a\nOURS\n", 2, b""),
        ];
        for r in &cases {
            assert_eq!(classify(&r.after(), r), State::Done, "{r:?}");
            assert_eq!(classify(&r.before, r), State::NotStarted, "{r:?}");
            let states = torn_states(r);
            for state in &states {
                assert_eq!(classify(state, r), State::Torn, "{state:?} of {r:?}");
            }
            // The owner's changes are not ours: a byte changed before `keep`, a line added at
            // the end, the content replaced, the file emptied.
            let mut prefix_changed = r.before.clone();
            prefix_changed[0] ^= 0x20;
            let mut grown = r.after();
            grown.extend_from_slice(b"their new line\n");
            for foreign in [
                prefix_changed,
                grown,
                b"something else\n".to_vec(),
                Vec::new(),
            ] {
                if foreign == r.before || foreign == r.after() {
                    continue;
                }
                assert_eq!(
                    classify(&foreign, r),
                    State::Foreign,
                    "{foreign:?} of {r:?}"
                );
            }
        }
        // A middle cut torn after the owner appended: foreign.
        let r = &cases[4];
        let mut torn_then_theirs = torn_states(r)[1].clone();
        torn_then_theirs.extend_from_slice(b"x\n");
        assert_eq!(classify(&torn_then_theirs, r), State::Foreign);
    }
}
