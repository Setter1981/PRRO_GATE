//! The hosts line, with `--manage-hosts`: put in at start, taken out at stop, so that while the
//! bridge is not running nothing on this computer is sent to a port nobody listens on.
//!
//! The line is exactly the one `windows/link-relay/relay-hosts.ps1` writes —
//! [`LINE`], same text, same marker — so the script and the bridge stay interchangeable: a
//! line the script wrote is found (not doubled) and taken out at stop; a line the bridge wrote
//! is taken out by `relay-hosts-off.cmd`.
//!
//! * Exactly that line counts as ours (same letters, same case, nothing before or after it).
//! * A line for the same name WITHOUT our marker (written by someone else) is left alone and
//!   reported; ours is then not added (the first line for a name wins, so ours would change
//!   nothing — or would fight theirs).
//! * Every other line, the encoding and the line breaks stay as they are: the change is an
//!   append or a cut, through [`crate::edit`] (in place, checked, written back on any
//!   mismatch). A UTF-16 hosts file is not touched.
//! * After a change the DNS cache is cleared (`ipconfig /flushdns`, as the script does).

use std::path::{Path, PathBuf};

use crate::edit::{self, Decision, Edited};
use crate::intent::Slot;
use crate::scope::UPSTREAM_NAME;

/// The line, exactly as `relay-hosts.ps1` writes it.
pub const LINE: &str = "127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal";

/// This computer's hosts file (`%SystemRoot%\System32\drivers\etc\hosts`).
#[cfg(windows)]
pub fn system_file() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root).join("System32\\drivers\\etc\\hosts")
}

/// Off Windows `--manage-hosts` is refused; this is only for the type's sake.
#[cfg(not(windows))]
pub fn system_file() -> PathBuf {
    PathBuf::from("/etc/hosts")
}

/// The lines with where each starts and ends (line break not included).
fn lines(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let end = bytes[start..]
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')
            .map_or(bytes.len(), |n| start + n);
        found.push((start, end));
        start = end + edit::break_at(bytes, end);
    }
    found
}

/// Does a hosts line (comment stripped) map [`UPSTREAM_NAME`]?
fn maps_the_name(line: &[u8]) -> bool {
    let text = String::from_utf8_lossy(line);
    let active = text.split('#').next().unwrap_or("");
    let mut fields = active.split_whitespace();
    fields.next().is_some() && fields.any(|name| name.eq_ignore_ascii_case(UPSTREAM_NAME))
}

/// Lines for the name that are not ours.
pub fn foreign_lines(bytes: &[u8]) -> Vec<String> {
    lines(bytes)
        .into_iter()
        .map(|(start, end)| &bytes[start..end])
        .filter(|line| *line != LINE.as_bytes() && maps_the_name(line))
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect()
}

fn ours(bytes: &[u8]) -> Vec<(usize, usize)> {
    lines(bytes)
        .into_iter()
        .filter(|&(start, end)| &bytes[start..end] == LINE.as_bytes())
        .collect()
}

/// The decision to put the line in (pure).
pub fn plan_add(bytes: &[u8]) -> Decision {
    if edit::is_utf16(bytes) {
        return Decision::Leave("the hosts file is UTF-16: not touched".to_owned());
    }
    if !ours(bytes).is_empty() {
        return Decision::Leave("the line is already there".to_owned());
    }
    let foreign = foreign_lines(bytes);
    if !foreign.is_empty() {
        return Decision::Leave(format!(
            "another line for {UPSTREAM_NAME}, not written by the bridge or relay-hosts: '{}' - \
             left alone, ours not added",
            foreign.join("', '")
        ));
    }
    let eol = edit::line_ending(bytes, b"\r\n");
    edit::append(bytes, LINE.as_bytes(), eol)
}

/// The decision to take every copy of the line out (pure); the other lines stay.
pub fn plan_remove(bytes: &[u8]) -> Decision {
    let spans: Vec<(usize, usize)> = ours(bytes)
        .into_iter()
        .map(|(start, end)| edit::whole_line_span(bytes, start, end))
        .collect();
    if spans.is_empty() {
        return Decision::Leave("the line is not there".to_owned());
    }
    edit::cut(bytes, &spans)
}

/// The other lines, in order (our line left out).
fn others(bytes: &[u8]) -> Vec<Vec<u8>> {
    lines(bytes)
        .into_iter()
        .map(|(start, end)| bytes[start..end].to_vec())
        .filter(|line| line.as_slice() != LINE.as_bytes())
        .collect()
}

/// The check after a change: the other lines as they were, ours `count` times.
fn check(before: &[u8], after: &[u8], count: usize) -> Result<(), String> {
    if others(after) != others(before) {
        return Err("the other lines are not as they were".to_owned());
    }
    let found = ours(after).len();
    if found != count {
        return Err(format!("our line is there {found} time(s), not {count}"));
    }
    Ok(())
}

fn change(file: &Path, slot: &Slot, plan: fn(&[u8]) -> Decision, count: usize) -> Edited {
    edit::edit(
        file,
        slot,
        plan,
        |before, after| check(before, after, count),
        |_| None,
    )
}

/// Puts the line into `file` (see the module); `slot`: its intent record.
pub fn add(file: &Path, slot: &Slot) -> Edited {
    change(file, slot, plan_add, 1)
}

/// Takes the line out of `file` (see the module); `slot`: its intent record.
pub fn remove(file: &Path, slot: &Slot) -> Edited {
    change(file, slot, plan_remove, 0)
}

/// A program of Windows' own, by its full path (never found through the search path).
pub fn system32(program: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root).join("System32").join(program)
}

/// After a change to the hosts file: the DNS cache cleared, as `relay-hosts.ps1` does. What it
/// said, for the journal.
pub fn flush_dns_cache() -> String {
    if !cfg!(windows) {
        return "no DNS cache to clear here".to_owned();
    }
    match std::process::Command::new(system32("ipconfig.exe"))
        .arg("/flushdns")
        .output()
    {
        Ok(output) if output.status.success() => "DNS cache cleared".to_owned(),
        Ok(output) => format!("ipconfig /flushdns failed ({})", output.status),
        Err(e) => format!("ipconfig /flushdns cannot run ({e})"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::edit::Outcome;
    use crate::tests::TempDir;

    fn apply(bytes: &[u8], decision: Decision) -> Vec<u8> {
        match decision {
            Decision::Change { keep, tail } => [&bytes[..keep], &tail[..]].concat(),
            Decision::Leave(why) => panic!("left: {why}"),
        }
    }

    #[test]
    fn the_line_is_the_one_relay_hosts_writes() {
        // windows/link-relay/relay-hosts.ps1: $Line = '127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal'
        let script = include_str!("../../link-relay/relay-hosts.ps1");
        assert!(
            script.contains(&format!("$Line = '{LINE}'")),
            "the script's line changed"
        );
    }

    #[test]
    fn added_and_removed_keeping_everything_else() {
        for before in [
            &b"# Copyright (c) Microsoft Corp.\r\n#\r\n127.0.0.1 localhost\r\n"[..],
            b"# Copyright\r\n127.0.0.1 localhost",
            b"127.0.0.1 localhost\n::1 localhost\n",
            b"\xEF\xBB\xBF# with a BOM\n10.0.0.2 nas\n",
            b"",
        ] {
            let added = apply(before, plan_add(before));
            assert!(added.starts_with(before), "{before:?}");
            assert_eq!(ours(&added).len(), 1, "{added:?}");
            assert_eq!(
                added.ends_with(b"\n"),
                before.is_empty() || before.ends_with(b"\n"),
                "final line break: {added:?}"
            );
            assert!(check(before, &added, 1).is_ok());
            assert_eq!(apply(&added, plan_remove(&added)), before, "{added:?}");
        }
        // In a CRLF file the line ends with CRLF; an empty file gets CRLF (Windows').
        assert_eq!(
            apply(b"a\r\n", plan_add(b"a\r\n")),
            format!("a\r\n{LINE}\r\n").as_bytes()
        );
        assert_eq!(apply(b"", plan_add(b"")), format!("{LINE}\r\n").as_bytes());
    }

    #[test]
    fn a_line_written_by_the_script_is_not_doubled_and_is_taken_out() {
        // What relay-hosts.ps1 -Action On leaves.
        let by_script = format!("127.0.0.1 localhost\r\n{LINE}\r\n");
        assert_eq!(
            plan_add(by_script.as_bytes()),
            Decision::Leave("the line is already there".to_owned())
        );
        assert_eq!(
            apply(by_script.as_bytes(), plan_remove(by_script.as_bytes())),
            b"127.0.0.1 localhost\r\n"
        );
        // Every copy goes; the rest stays.
        let twice = format!("{LINE}\na\n{LINE}\nb");
        assert_eq!(
            apply(twice.as_bytes(), plan_remove(twice.as_bytes())),
            b"a\nb"
        );
    }

    #[test]
    fn a_line_for_the_name_without_our_marker_is_left_alone() {
        for theirs in [
            "127.0.0.1 cabinet.tax.gov.ua",
            "10.1.2.3\tCABINET.tax.gov.ua other.name # their note",
            "127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal ",
        ] {
            let bytes = format!("127.0.0.1 localhost\r\n{theirs}\r\n");
            match plan_add(bytes.as_bytes()) {
                Decision::Leave(why) => {
                    assert!(why.contains("not written by the bridge"), "{why}");
                    assert!(why.contains(theirs), "{why}");
                }
                other => panic!("{theirs:?}: {other:?}"),
            }
            assert_eq!(
                plan_remove(bytes.as_bytes()),
                Decision::Leave("the line is not there".to_owned())
            );
        }
        // Comments and other names are not lines for the name.
        for not_theirs in [
            "# 127.0.0.1 cabinet.tax.gov.ua",
            "127.0.0.1 xcabinet.tax.gov.ua",
            "127.0.0.1 localhost # cabinet.tax.gov.ua",
        ] {
            assert!(
                foreign_lines(not_theirs.as_bytes()).is_empty(),
                "{not_theirs}"
            );
        }
    }

    #[test]
    fn a_utf16_hosts_file_is_not_touched() {
        let utf16 = b"\xFF\xFE1\x002\x007\x00";
        assert!(matches!(plan_add(utf16), Decision::Leave(why) if why.contains("UTF-16")));
    }

    #[test]
    fn the_file_is_changed_in_place_and_put_back() {
        let dir = TempDir::new("hosts-file");
        let slot = Slot::new(&dir.path().join("state"), "hosts");
        let path = dir.path().join("hosts");
        let original = b"# hosts\r\n127.0.0.1 localhost\r\n".to_vec();
        fs::write(&path, &original).unwrap();
        assert!(matches!(
            add(&path, &slot).result,
            Ok(Outcome::Changed { .. })
        ));
        assert!(matches!(add(&path, &slot).result, Ok(Outcome::Left(_))));
        assert_eq!(
            fs::read(&path).unwrap(),
            [&original[..], LINE.as_bytes(), b"\r\n"].concat()
        );
        assert!(matches!(
            remove(&path, &slot).result,
            Ok(Outcome::Changed { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(matches!(remove(&path, &slot).result, Ok(Outcome::Left(_))));
    }

    /// F3: an append of our line cut short ("... # link-rel") is not somebody else's line: the
    /// intent record finishes it at the next check, and it is taken out at stop.
    #[test]
    fn a_line_cut_short_is_finished_not_taken_for_somebody_elses() {
        let dir = TempDir::new("hosts-torn");
        let slot = Slot::new(&dir.path().join("state"), "hosts");
        let path = dir.path().join("hosts");
        let original = b"127.0.0.1 localhost\r\n".to_vec();
        let Decision::Change { keep, tail } = plan_add(&original) else {
            panic!("no change")
        };
        let record = crate::intent::Record {
            path: path.clone(),
            read_only: false,
            before: original.clone(),
            keep,
            tail: tail.clone(),
        };
        let torn = [&original[..], &tail[..40]].concat();
        assert!(
            !foreign_lines(&torn).is_empty(),
            "the premise: it looks like theirs"
        );
        fs::write(&path, &torn).unwrap();
        slot.write(&record).unwrap();
        let edited = add(&path, &slot);
        assert_eq!(
            edited.result,
            Ok(Outcome::Left("the line is already there".to_owned()))
        );
        assert!(edited.note.unwrap_or_default().contains("FINISHED"));
        assert_eq!(fs::read(&path).unwrap(), record.after());
        assert!(matches!(
            remove(&path, &slot).result,
            Ok(Outcome::Changed { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
    }
}
