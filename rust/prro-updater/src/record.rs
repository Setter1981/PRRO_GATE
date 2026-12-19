//! The local record (design §4.3, §4.5, §15): one JSON file per installed copy of a component,
//! `<state>/records/<id>.<instance>.json` — the "where" of a component on this PC.
//!
//! ```json
//! { "record_schema": 1,
//!   "id": "maria304-tap", "instance": "1", "kind": "unit",
//!   "root": "<absolute path of the component's own folder>",
//!   "variant": "i686-win7-windows-gnu",
//!   "unit": { "type": "windows-service", "name": "PrroMaria304Tap" },
//!   "heartbeat": "<absolute path of its heartbeat file>",
//!   "managed_by": null }
//! ```
//!
//! Written by ONE function, [`register`] (and removed by [`forget`]), which the command line
//! calls for an administrator; the update service itself never invents a record.
//!
//! `record_schema` is required: a higher one than this build reads is `refused: written by a
//! newer installer` (a restricting field may have been added). Within schema 1 unknown fields
//! are ignored. Required: `id`, `kind`, `root`, and for a `unit` its `unit.type`.
//!
//! **What this build checks** at `register`, and on every record it reads: the fields' shapes;
//! `root` absolute, with no `..`; no two records with one `(id, instance)` and no root that
//! equals, contains or lies inside another record's root, the update service's own state or
//! program folder, or a protected folder of the configuration — every record involved is
//! refused; a unit type the platform does not know is `not supported here`. At `register` also:
//! the root exists, is a folder, and neither it nor any folder above it is a link.
//!
//! **What it does not check yet** — both need the platform module that the first build which
//! replaces a program brings (slice K4, design §9.2, §19), and both are checked again "before
//! every swap" by that build: that the root and every folder above it are *closed* (owner and
//! access list), and that the unit starts with the system. This build replaces nothing.

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::names::{is_token, is_variant};

/// The record schema this build reads and writes.
pub const RECORD_SCHEMA: u64 = 1;

/// The records' folder inside the state folder.
pub const RECORDS_DIR: &str = "records";

/// One installed copy of a component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: String,
    pub instance: String,
    pub kind: String,
    pub root: PathBuf,
    /// Which of the descriptor's variants this copy is; `None`: the update service's own
    /// target ([`register`] always writes it).
    pub variant: Option<String>,
    pub unit: Option<Unit>,
    pub heartbeat: Option<PathBuf>,
    /// Not `None`: managed elsewhere (§4.5) — compared and reported, never written.
    pub managed_by: Option<String>,
}

/// The platform's unit, opaque above the platform module (§4.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    #[serde(rename = "type")]
    pub unit_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Unit {
    /// How the unit is named for a person: `<type>:<name or label>`.
    pub fn shown(&self) -> String {
        let name = self
            .name
            .as_deref()
            .or(self.label.as_deref())
            .unwrap_or("-");
        format!("{}:{name}", self.unit_type)
    }
}

/// A record's file name: `<id>.<instance>.json` (both tokens, so the name is unambiguous and a
/// plain file name).
pub fn file_name(id: &str, instance: &str) -> String {
    format!("{id}.{instance}.json")
}

/// A name of a unit or a label: some text, no control characters.
fn is_plain_text(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(char::is_control)
}

impl Record {
    /// Why the record's fields are not well formed, if they are not.
    pub fn problem(&self) -> Option<String> {
        if !is_token(&self.id) {
            return Some(format!(
                "the id {:?} is not a token of a-z, 0-9 and -",
                self.id
            ));
        }
        if !is_token(&self.instance) {
            return Some(format!(
                "the instance {:?} is not a token of a-z, 0-9 and -",
                self.instance
            ));
        }
        if self.kind != "unit" {
            return Some(format!(
                "the kind {:?} is not one this build knows (unit)",
                self.kind
            ));
        }
        if !self.root.is_absolute() {
            return Some(format!(
                "the root {} is not an absolute path",
                self.root.display()
            ));
        }
        if self.root.components().any(|c| c == Component::ParentDir) {
            return Some(format!("the root {} has .. in it", self.root.display()));
        }
        if let Some(variant) = &self.variant {
            if !is_variant(variant) {
                return Some(format!(
                    "the variant {variant:?} is not a token of a-z, 0-9, _, . and -"
                ));
            }
        }
        let Some(unit) = &self.unit else {
            return Some("a unit record needs unit.type".into());
        };
        if !is_token(&unit.unit_type) {
            return Some(format!(
                "unit.type {:?} is not a token of a-z, 0-9 and -",
                unit.unit_type
            ));
        }
        let needed = match unit.unit_type.as_str() {
            "windows-service" | "systemd" => Some(("name", unit.name.as_deref())),
            "launchd" => Some(("label", unit.label.as_deref())),
            _ => None,
        };
        if let Some((member, value)) = needed {
            if !value.is_some_and(is_plain_text) {
                return Some(format!(
                    "a {} unit needs unit.{member} (text without control characters)",
                    unit.unit_type
                ));
            }
        }
        if let Some(heartbeat) = &self.heartbeat {
            if !heartbeat.is_absolute() {
                return Some(format!(
                    "the heartbeat {} is not an absolute path",
                    heartbeat.display()
                ));
            }
        }
        if let Some(by) = &self.managed_by {
            if !is_token(by) {
                return Some(format!(
                    "managed_by {by:?} is not a token of a-z, 0-9 and -"
                ));
            }
        }
        None
    }

    /// The record as its file holds it.
    pub fn to_json(&self) -> Result<Vec<u8>, String> {
        let text = |p: &Path| {
            p.to_str()
                .map(str::to_string)
                .ok_or_else(|| format!("the path {} is not text", p.display()))
        };
        let out = RecordOut {
            record_schema: RECORD_SCHEMA,
            id: &self.id,
            instance: &self.instance,
            kind: &self.kind,
            root: text(&self.root)?,
            variant: self.variant.as_deref(),
            unit: self.unit.as_ref(),
            heartbeat: self.heartbeat.as_deref().map(text).transpose()?,
            managed_by: self.managed_by.as_deref(),
        };
        let mut bytes = serde_json::to_vec_pretty(&out).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

#[derive(Serialize)]
struct RecordOut<'a> {
    record_schema: u64,
    id: &'a str,
    instance: &'a str,
    kind: &'a str,
    root: String,
    variant: Option<&'a str>,
    unit: Option<&'a Unit>,
    heartbeat: Option<String>,
    managed_by: Option<&'a str>,
}

#[derive(Deserialize)]
struct SchemaOnly {
    record_schema: u64,
}

#[derive(Deserialize)]
struct RecordIn {
    id: String,
    #[serde(default)]
    instance: Option<String>,
    kind: String,
    root: String,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    unit: Option<Unit>,
    #[serde(default)]
    heartbeat: Option<String>,
    #[serde(default)]
    managed_by: Option<String>,
}

/// Parse a record file's bytes (schema first: a newer one is not read further).
pub fn parse_record(bytes: &[u8]) -> Result<Record, String> {
    let schema = serde_json::from_slice::<SchemaOnly>(bytes)
        .map_err(|e| format!("not a record: {e}"))?
        .record_schema;
    if schema > RECORD_SCHEMA {
        return Err(format!(
            "written by a newer installer (record_schema {schema}; this build reads \
             {RECORD_SCHEMA})"
        ));
    }
    if schema < RECORD_SCHEMA {
        return Err(format!("record_schema {schema} is not a record schema"));
    }
    let raw: RecordIn = serde_json::from_slice(bytes).map_err(|e| format!("not a record: {e}"))?;
    let record = Record {
        id: raw.id,
        instance: raw.instance.unwrap_or_else(|| "1".to_string()),
        kind: raw.kind,
        root: PathBuf::from(raw.root),
        variant: raw.variant,
        unit: raw.unit,
        heartbeat: raw.heartbeat.map(PathBuf::from),
        managed_by: raw.managed_by,
    };
    match record.problem() {
        Some(why) => Err(why),
        None => Ok(record),
    }
}

/// Do two folders overlap — equal, or one inside the other? Compared by their components
/// (`case_insensitive`: as the platform's file system compares them).
pub fn overlaps(a: &Path, b: &Path, case_insensitive: bool) -> bool {
    let key = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| {
                let s = c.as_os_str().to_string_lossy();
                if case_insensitive {
                    s.to_lowercase()
                } else {
                    s.into_owned()
                }
            })
            .collect()
    };
    let (a, b) = (key(a), key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// A folder no record's root may overlap, with how a person calls it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guarded {
    pub label: &'static str,
    pub path: PathBuf,
}

/// The set rules (§4.3, §15), for every record: why it is refused — `(id, instance)` also in
/// another record, a root overlapping another record's root, or a root overlapping a guarded
/// folder — or `None`. Every record involved is refused.
pub fn set_problems(
    records: &[(&str, &Record)],
    guarded: &[Guarded],
    case_insensitive: bool,
) -> Vec<Option<String>> {
    records
        .iter()
        .enumerate()
        .map(|(i, (_, record))| {
            for (j, (other_file, other)) in records.iter().enumerate() {
                if i == j {
                    continue;
                }
                if record.id == other.id && record.instance == other.instance {
                    return Some(format!(
                        "{} {} is registered twice (also in {other_file})",
                        record.id, record.instance
                    ));
                }
                if overlaps(&record.root, &other.root, case_insensitive) {
                    return Some(format!("its root overlaps the root in {other_file}"));
                }
            }
            guarded
                .iter()
                .find(|g| overlaps(&record.root, &g.path, case_insensitive))
                .map(|g| format!("its root overlaps {} {}", g.label, g.path.display()))
        })
        .collect()
}

/// One record file read from the records' folder: its name, the record as it parsed on its
/// own (or why it did not), and — for one that parsed — why the set rules refuse it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub file: String,
    pub record: Result<Record, String>,
    pub conflict: Option<String>,
}

/// The names of the record files in `dir`: `*.json`, not beginning with `.` (that is a file
/// being written), in name order. No folder: none.
fn record_file_names(dir: &Path) -> Result<Vec<String>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".json") && !name.starts_with('.') {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Every record file of `<state>/records`, each parsed on its own.
fn read_record_files(state: &Path) -> Result<Vec<Loaded>, String> {
    let dir = state.join(RECORDS_DIR);
    Ok(record_file_names(&dir)?
        .into_iter()
        .map(|file| {
            let record = std::fs::read(dir.join(&file))
                .map_err(|e| format!("cannot be read: {e}"))
                .and_then(|bytes| parse_record(&bytes));
            Loaded {
                file,
                record,
                conflict: None,
            }
        })
        .collect())
}

/// The records of `<state>/records`, each parsed — then the set rules applied to those that
/// parsed ([`set_problems`]).
pub fn load_records(
    state: &Path,
    guarded: &[Guarded],
    case_insensitive: bool,
) -> Result<Vec<Loaded>, String> {
    let mut loaded = read_record_files(state)?;
    let problems = {
        let parsed: Vec<(&str, &Record)> = loaded
            .iter()
            .filter_map(|l| l.record.as_ref().ok().map(|r| (l.file.as_str(), r)))
            .collect();
        set_problems(&parsed, guarded, case_insensitive)
    };
    for (l, problem) in loaded.iter_mut().filter(|l| l.record.is_ok()).zip(problems) {
        l.conflict = problem;
    }
    Ok(loaded)
}

/// Why `root` cannot be a component's root on this PC now: it does not exist, is not a folder,
/// or it or a folder above it is a link (§9.2 "no links").
pub fn root_problem(root: &Path) -> Option<String> {
    let meta = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(e) => return Some(format!("the root {}: {e}", root.display())),
    };
    if meta.file_type().is_symlink() {
        return Some(format!("the root {} is a link", root.display()));
    }
    if !meta.is_dir() {
        return Some(format!("the root {} is not a folder", root.display()));
    }
    root.ancestors()
        .skip(1)
        .find(|above| std::fs::symlink_metadata(above).is_ok_and(|m| m.file_type().is_symlink()))
        .map(|above| format!("the folder {} above the root is a link", above.display()))
}

/// What [`register`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registered {
    /// A new record file.
    New(String),
    /// The record of the same `(id, instance)` replaced in its own file.
    Replaced(String),
}

/// Register one installed copy (§4.3): the record's fields, a unit type the platform knows
/// (unless managed elsewhere), the root on this PC, the set rules against every other record
/// and the guarded folders — then the file, written under a fresh name and renamed into place.
/// Refuses while another record file cannot be read (its root is unknown, so the set rules
/// cannot be applied).
pub fn register(
    state: &Path,
    record: &Record,
    guarded: &[Guarded],
    unit_types: &[&str],
    case_insensitive: bool,
) -> Result<Registered, String> {
    if let Some(why) = record.problem() {
        return Err(why);
    }
    if record.managed_by.is_none() {
        let unit_type = record.unit.as_ref().map_or("", |u| u.unit_type.as_str());
        if !unit_types.contains(&unit_type) {
            return Err(format!(
                "the unit type {unit_type} is not supported here (this platform: {})",
                unit_types.join(", ")
            ));
        }
    }
    if let Some(why) = root_problem(&record.root) {
        return Err(why);
    }
    let file = file_name(&record.id, &record.instance);
    // Every other record file as it parses on its own (records that conflict with each other
    // still have known roots and take part).
    let existing = read_record_files(state)?;
    let mut set: Vec<(&str, &Record)> = Vec::new();
    let mut replaces = false;
    for l in &existing {
        if l.file == file {
            replaces = true;
            continue;
        }
        match &l.record {
            Ok(r) => set.push((l.file.as_str(), r)),
            Err(why) => {
                return Err(format!(
                    "{RECORDS_DIR}/{} cannot be read ({why}); forget it or repair it first",
                    l.file
                ))
            }
        }
    }
    set.push((file.as_str(), record));
    if let Some(Some(why)) = set_problems(&set, guarded, case_insensitive).pop() {
        return Err(why);
    }
    write_record(&state.join(RECORDS_DIR), &file, &record.to_json()?)
        .map_err(|e| format!("{}: {e}", state.join(RECORDS_DIR).join(&file).display()))?;
    Ok(if replaces {
        Registered::Replaced(file)
    } else {
        Registered::New(file)
    })
}

/// Write `bytes` as `<dir>/<file>`: a fresh name, created new (never over an existing name),
/// flushed, then renamed over the record's name.
fn write_record(dir: &Path, file: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let temp = dir.join(format!(".{file}.{}.{nanos}.tmp", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&temp, dir.join(file)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written?;
    prro_release_trust::sync_dir_of(&dir.join(file));
    Ok(())
}

/// Remove the record(s) of `(id, instance)` — every file in the records' folder whose `id` and
/// `instance` (default `"1"`) say so, read leniently so that a record this build cannot read
/// in full (a newer schema) can still be forgotten. Returns the files removed; none is a
/// refusal.
pub fn forget(state: &Path, id: &str, instance: &str) -> Result<Vec<String>, String> {
    if !is_token(id) || !is_token(instance) {
        return Err(format!(
            "{id:?} {instance:?}: an id and an instance are tokens of a-z, 0-9 and -"
        ));
    }
    let dir = state.join(RECORDS_DIR);
    let mut removed = Vec::new();
    for name in record_file_names(&dir)? {
        let path = dir.join(&name);
        let Some(value) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        else {
            continue;
        };
        let matches = value["id"].as_str() == Some(id)
            && value["instance"].as_str().unwrap_or("1") == instance;
        if matches {
            std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            removed.push(name);
        }
    }
    if removed.is_empty() {
        return Err(format!("no record of {id} {instance}"));
    }
    prro_release_trust::sync_dir_of(&dir.join(&removed[0]));
    Ok(removed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A real folder for roots (links resolved, so "a folder above is a link" never fires on
    /// a temporary folder that itself sits under a link).
    pub(crate) fn real_dir() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let p = std::fs::canonicalize(t.path()).unwrap();
        (t, p)
    }

    /// Only a records folder that is ABSENT means "no records". One that is there and cannot
    /// be listed — here a file in its place — is an error naming it: taking it for empty
    /// would show a PC with installed programs as a PC with none, and let `register` write
    /// beside records it never saw.
    #[test]
    fn a_missing_records_folder_is_no_records_an_unlistable_one_is_an_error() {
        let (_t, state) = real_dir();
        let dir = state.join(RECORDS_DIR);
        assert_eq!(record_file_names(&dir), Ok(Vec::new()));
        std::fs::write(&dir, b"not a folder").unwrap();
        let why = record_file_names(&dir).unwrap_err();
        assert!(why.starts_with(&format!("{}: ", dir.display())), "{why}");
        assert!(read_record_files(&state).is_err());
    }

    pub(crate) fn a_record(id: &str, root: &Path) -> Record {
        Record {
            id: id.into(),
            instance: "1".into(),
            kind: "unit".into(),
            root: root.to_path_buf(),
            variant: Some("x86_64-unknown-linux-gnu".into()),
            unit: Some(Unit {
                unit_type: "systemd".into(),
                name: Some(format!("{id}.service")),
                label: None,
            }),
            heartbeat: None,
            managed_by: None,
        }
    }

    fn with(r: &Record, edit: impl FnOnce(&mut Record)) -> Record {
        let mut r = r.clone();
        edit(&mut r);
        r
    }

    const LINUX: &[&str] = &["systemd"];

    #[test]
    fn a_record_round_trips_through_its_file() {
        let (_t, dir) = real_dir();
        let r = with(&a_record("maria304-tap", &dir), |r| {
            r.heartbeat = Some(dir.join("beat.json"));
            r.managed_by = Some("package".into());
        });
        let bytes = r.to_json().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(
            text.starts_with("{\n  \"record_schema\": 1,\n  \"id\": \"maria304-tap\""),
            "{text}"
        );
        assert!(text.ends_with("}\n"));
        assert_eq!(parse_record(&bytes).unwrap(), r);
        // `null` for what a record does not have, as the design writes it.
        let plain = a_record("x", &dir).to_json().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!(v["managed_by"], serde_json::Value::Null);
        assert_eq!(v["heartbeat"], serde_json::Value::Null);
        assert_eq!(
            v["unit"],
            serde_json::json!({"type": "systemd", "name": "x.service"})
        );
    }

    /// The schema first: a newer one is refused as such before anything else is read; schema
    /// 0 is no schema; no schema is not a record.
    #[test]
    fn a_record_of_a_newer_schema_is_refused_unread() {
        assert_eq!(
            parse_record(br#"{"record_schema":2,"id":"Not A Token"}"#),
            Err("written by a newer installer (record_schema 2; this build reads 1)".into())
        );
        assert_eq!(
            parse_record(br#"{"record_schema":0}"#),
            Err("record_schema 0 is not a record schema".into())
        );
        assert!(parse_record(br#"{"id":"x"}"#)
            .unwrap_err()
            .starts_with("not a record: missing field `record_schema`"));
        assert!(parse_record(b"[]").unwrap_err().starts_with("not a record"));
    }

    /// Within schema 1: unknown fields ignored, `instance` defaults to "1", the required
    /// fields are required.
    #[test]
    fn a_schema_1_record_ignores_unknown_fields_and_requires_its_own() {
        let (_t, dir) = real_dir();
        let root = serde_json::to_string(&dir.display().to_string()).unwrap();
        let text = format!(
            r#"{{"record_schema":1,"id":"tls-bridge","kind":"unit","root":{root},
                "unit":{{"type":"systemd","name":"b.service","future":1}},"future":true}}"#
        );
        let r = parse_record(text.as_bytes()).unwrap();
        assert_eq!(r.instance, "1");
        assert_eq!(r.variant, None);
        assert_eq!(r.unit.unwrap().name.as_deref(), Some("b.service"));
        for missing in ["id", "kind", "root"] {
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            let mut v = v.as_object().unwrap().clone();
            v.remove(missing);
            let got = parse_record(serde_json::to_string(&v).unwrap().as_bytes()).unwrap_err();
            assert!(got.contains(&format!("missing field `{missing}`")), "{got}");
        }
        let no_type = text.replace(r#""type":"systemd","#, "");
        assert!(parse_record(no_type.as_bytes())
            .unwrap_err()
            .contains("missing field `type`"));
        let no_unit =
            format!(r#"{{"record_schema":1,"id":"tls-bridge","kind":"unit","root":{root}}}"#);
        assert_eq!(
            parse_record(no_unit.as_bytes()),
            Err("a unit record needs unit.type".into())
        );
    }

    /// Every field's shape, refused with its reason.
    #[test]
    fn every_field_of_a_record_is_checked() {
        let (_t, dir) = real_dir();
        let r = a_record("maria304-tap", &dir);
        assert_eq!(r.problem(), None);
        let cases: Vec<(Record, &str)> = vec![
            (
                with(&r, |r| r.id = "Tap".into()),
                "the id \"Tap\" is not a token",
            ),
            (
                with(&r, |r| r.instance = "".into()),
                "the instance \"\" is not a token",
            ),
            (
                with(&r, |r| r.instance = "a.b".into()),
                "the instance \"a.b\" is not a token",
            ),
            (
                with(&r, |r| r.kind = "session".into()),
                "the kind \"session\" is not one this build knows",
            ),
            (
                with(&r, |r| r.root = PathBuf::from("relative/dir")),
                "is not an absolute path",
            ),
            (
                // Built as text: on Windows `dir` is a verbatim path (`\\?\C:\…`), and joining
                // `..` to one removes the last folder instead of keeping the `..`.
                with(&r, |r| {
                    let sep = std::path::MAIN_SEPARATOR;
                    r.root = PathBuf::from(format!("{}{sep}..{sep}x", dir.display()));
                }),
                "has .. in it",
            ),
            (
                with(&r, |r| r.variant = Some("X86".into())),
                "the variant \"X86\" is not a token",
            ),
            (with(&r, |r| r.unit = None), "a unit record needs unit.type"),
            (
                with(&r, |r| {
                    r.unit.as_mut().unwrap().unit_type = "Systemd".into()
                }),
                "unit.type \"Systemd\" is not a token",
            ),
            (
                with(&r, |r| r.unit.as_mut().unwrap().name = None),
                "a systemd unit needs unit.name",
            ),
            (
                with(&r, |r| r.unit.as_mut().unwrap().name = Some("".into())),
                "a systemd unit needs unit.name",
            ),
            (
                with(&r, |r| r.unit.as_mut().unwrap().name = Some("a\nb".into())),
                "a systemd unit needs unit.name",
            ),
            (
                with(&r, |r| {
                    r.unit = Some(Unit {
                        unit_type: "windows-service".into(),
                        name: None,
                        label: Some("x".into()),
                    })
                }),
                "a windows-service unit needs unit.name",
            ),
            (
                with(&r, |r| {
                    r.unit = Some(Unit {
                        unit_type: "launchd".into(),
                        name: Some("x".into()),
                        label: None,
                    })
                }),
                "a launchd unit needs unit.label",
            ),
            (
                with(&r, |r| r.heartbeat = Some(PathBuf::from("beat.json"))),
                "the heartbeat beat.json is not an absolute path",
            ),
            (
                with(&r, |r| r.managed_by = Some("Package".into())),
                "managed_by \"Package\" is not a token",
            ),
        ];
        for (record, why) in cases {
            let got = record
                .problem()
                .unwrap_or_else(|| panic!("{record:?} accepted"));
            assert!(got.contains(why), "{got}");
        }
        // The types' own members, and a type this build does not know needs none.
        for good in [
            Unit {
                unit_type: "windows-service".into(),
                name: Some("PrroMaria304Tap".into()),
                label: None,
            },
            Unit {
                unit_type: "launchd".into(),
                name: None,
                label: Some("ua.prro.tap".into()),
            },
            Unit {
                unit_type: "openrc".into(),
                name: None,
                label: None,
            },
        ] {
            assert_eq!(
                with(&r, |r| r.unit = Some(good.clone())).problem(),
                None,
                "{good:?}"
            );
        }
        assert_eq!(
            Unit {
                unit_type: "launchd".into(),
                name: None,
                label: Some("l".into())
            }
            .shown(),
            "launchd:l"
        );
        assert_eq!(
            r.unit.as_ref().unwrap().shown(),
            "systemd:maria304-tap.service"
        );
        assert_eq!(
            Unit {
                unit_type: "openrc".into(),
                name: None,
                label: None
            }
            .shown(),
            "openrc:-"
        );
    }

    #[test]
    fn folders_overlap_when_equal_or_one_inside_the_other() {
        let p = PathBuf::from;
        assert!(overlaps(&p("/a/b"), &p("/a/b"), false));
        assert!(overlaps(&p("/a/b/c"), &p("/a/b"), false));
        assert!(overlaps(&p("/a/b"), &p("/a/b/c"), false));
        assert!(overlaps(&p("/a/b/"), &p("/a/b"), false));
        assert!(!overlaps(&p("/a/b"), &p("/a/bc"), false));
        assert!(!overlaps(&p("/a/b"), &p("/a/c"), false));
        assert!(!overlaps(&p("/a/B"), &p("/a/b"), false));
        assert!(overlaps(&p("/a/B"), &p("/a/b"), true));
        assert!(overlaps(&p("/A/b/C"), &p("/a/B"), true));
        assert!(!overlaps(&p("/a/B"), &p("/a/c"), true));
    }

    /// The set rules: one (id, instance) twice, overlapping roots, a guarded folder — every
    /// record involved is refused; two instances of one id in separate folders are fine.
    #[test]
    fn the_set_rules_refuse_every_record_involved() {
        let p = PathBuf::from;
        let a = a_record("tap", &p("/opt/tap1"));
        let a2 = with(&a, |r| {
            r.instance = "2".into();
            r.root = p("/opt/tap2");
        });
        let b = a_record("bridge", &p("/opt/bridge"));
        assert_eq!(
            set_problems(&[("a", &a), ("a2", &a2), ("b", &b)], &[], false),
            vec![None, None, None]
        );
        let twice = with(&a, |r| r.root = p("/opt/elsewhere"));
        assert_eq!(
            set_problems(&[("a", &a), ("t", &twice), ("b", &b)], &[], false),
            vec![
                Some("tap 1 is registered twice (also in t)".into()),
                Some("tap 1 is registered twice (also in a)".into()),
                None
            ]
        );
        let inside = a_record("inner", &p("/opt/tap1/sub"));
        assert_eq!(
            set_problems(&[("a", &a), ("i", &inside), ("b", &b)], &[], false),
            vec![
                Some("its root overlaps the root in i".into()),
                Some("its root overlaps the root in a".into()),
                None
            ]
        );
        let guarded = [
            Guarded {
                label: "a protected folder",
                path: p("/opt/gateway"),
            },
            Guarded {
                label: "the update service's state folder",
                path: p("/opt"),
            },
        ];
        let probs = set_problems(&[("b", &b)], &guarded[..1], false);
        assert_eq!(probs, vec![None]);
        let probs = set_problems(&[("b", &b)], &guarded, false);
        assert_eq!(
            probs,
            vec![Some(
                "its root overlaps the update service's state folder /opt".into()
            )]
        );
        let under_gw = a_record("x", &p("/opt/gateway/data"));
        assert_eq!(
            set_problems(&[("x", &under_gw)], &guarded[..1], false),
            vec![Some(
                "its root overlaps a protected folder /opt/gateway".into()
            )]
        );
        // Case: on a case-insensitive platform /OPT/TAP1 is /opt/tap1.
        let upper = a_record("up", &p("/OPT/TAP1"));
        assert_eq!(
            set_problems(&[("a", &a), ("u", &upper)], &[], false),
            vec![None, None]
        );
        assert!(set_problems(&[("a", &a), ("u", &upper)], &[], true)[0].is_some());
    }

    fn write(dir: &Path, name: &str, bytes: &[u8]) {
        std::fs::create_dir_all(dir.join(RECORDS_DIR)).unwrap();
        std::fs::write(dir.join(RECORDS_DIR).join(name), bytes).unwrap();
    }

    #[test]
    fn loading_reads_json_files_in_name_order_and_applies_the_set_rules() {
        let (_s, state) = real_dir();
        assert_eq!(load_records(&state, &[], false), Ok(vec![]));
        let (_r, roots) = real_dir();
        let a = a_record("a", &roots.join("a"));
        let b = a_record("b", &roots.join("b"));
        let inner = a_record("c", &roots.join("b").join("in"));
        write(&state, "b.1.json", &b.to_json().unwrap());
        write(&state, "a.1.json", &a.to_json().unwrap());
        write(&state, "c.1.json", &inner.to_json().unwrap());
        write(&state, "z.1.json", b"{not json");
        write(&state, ".a.1.json.123.tmp", b"partial");
        write(&state, ".hidden.json", b"partial");
        write(&state, "notes.txt", b"ignored");
        let loaded = load_records(&state, &[], false).unwrap();
        assert_eq!(
            loaded.iter().map(|l| l.file.as_str()).collect::<Vec<_>>(),
            vec!["a.1.json", "b.1.json", "c.1.json", "z.1.json"]
        );
        assert_eq!(loaded[0].record, Ok(a.clone()));
        assert_eq!(loaded[0].conflict, None);
        assert_eq!(loaded[1].record, Ok(b.clone()));
        assert_eq!(
            loaded[1].conflict,
            Some("its root overlaps the root in c.1.json".into())
        );
        assert_eq!(loaded[2].record, Ok(inner.clone()));
        assert_eq!(
            loaded[2].conflict,
            Some("its root overlaps the root in b.1.json".into())
        );
        assert!(loaded[3]
            .record
            .as_ref()
            .unwrap_err()
            .starts_with("not a record"));
        assert_eq!(loaded[3].conflict, None);
        // A guarded folder refuses the record whose root it overlaps.
        let guard = [Guarded {
            label: "a protected folder",
            path: roots.join("a"),
        }];
        let loaded = load_records(&state, &guard, false).unwrap();
        assert!(loaded[0]
            .conflict
            .as_ref()
            .unwrap()
            .contains("a protected folder"));
    }

    #[test]
    fn a_root_must_exist_be_a_folder_and_not_be_a_link() {
        let (_t, dir) = real_dir();
        assert_eq!(root_problem(&dir), None);
        let missing = dir.join("missing");
        assert!(root_problem(&missing)
            .unwrap()
            .starts_with(&format!("the root {}: ", missing.display())));
        let file = dir.join("file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            root_problem(&file),
            Some(format!("the root {} is not a folder", file.display()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_root_that_is_a_link_or_lies_under_one_is_refused() {
        let (_t, dir) = real_dir();
        let real = dir.join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            root_problem(&link),
            Some(format!("the root {} is a link", link.display()))
        );
        assert_eq!(
            root_problem(&link.join("sub")),
            Some(format!(
                "the folder {} above the root is a link",
                link.display()
            ))
        );
        assert_eq!(root_problem(&real.join("sub")), None);
    }

    #[test]
    fn register_writes_one_record_and_replaces_its_own() {
        let (_s, state) = real_dir();
        let (_r, roots) = real_dir();
        std::fs::create_dir_all(roots.join("tap")).unwrap();
        let r = a_record("maria304-tap", &roots.join("tap"));
        assert_eq!(
            register(&state, &r, &[], LINUX, false),
            Ok(Registered::New("maria304-tap.1.json".into()))
        );
        let file = state.join(RECORDS_DIR).join("maria304-tap.1.json");
        assert_eq!(parse_record(&std::fs::read(&file).unwrap()), Ok(r.clone()));
        let changed = with(&r, |r| r.heartbeat = Some(roots.join("beat.json")));
        assert_eq!(
            register(&state, &changed, &[], LINUX, false),
            Ok(Registered::Replaced("maria304-tap.1.json".into()))
        );
        assert_eq!(parse_record(&std::fs::read(&file).unwrap()), Ok(changed));
        // Nothing else is left in the folder (no temporary).
        assert_eq!(
            std::fs::read_dir(state.join(RECORDS_DIR)).unwrap().count(),
            1
        );
    }

    #[test]
    fn register_refuses_what_the_rules_refuse_and_writes_nothing() {
        let (_s, state) = real_dir();
        let (_r, roots) = real_dir();
        for d in ["tap", "tap/inner", "bridge"] {
            std::fs::create_dir_all(roots.join(d)).unwrap();
        }
        let tap = a_record("tap", &roots.join("tap"));
        register(&state, &tap, &[], LINUX, false).unwrap();
        let cases: Vec<(Record, Vec<Guarded>, &[&str], String)> = vec![
            (
                with(&tap, |r| r.id = "Bad".into()),
                vec![],
                LINUX,
                "the id \"Bad\" is not a token".into(),
            ),
            (
                a_record("bridge", &roots.join("bridge")),
                vec![],
                &["windows-service"],
                "the unit type systemd is not supported here (this platform: windows-service)"
                    .into(),
            ),
            (
                a_record("missing", &roots.join("missing")),
                vec![],
                LINUX,
                format!("the root {}: ", roots.join("missing").display()),
            ),
            (
                a_record("inner", &roots.join("tap").join("inner")),
                vec![],
                LINUX,
                "its root overlaps the root in tap.1.json".into(),
            ),
            (
                with(&tap, |r| {
                    r.id = "tap".into();
                    r.root = roots.join("bridge");
                    r.instance = "1".into();
                }),
                vec![],
                LINUX,
                "".into(),
            ),
            (
                a_record("bridge", &roots.join("bridge")),
                vec![Guarded {
                    label: "the update service's state folder",
                    path: roots.clone(),
                }],
                LINUX,
                "its root overlaps the update service's state folder".into(),
            ),
        ];
        for (record, guarded, types, why) in cases {
            let result = register(&state, &record, &guarded, types, false);
            if why.is_empty() {
                // The same (id, instance) is a replacement of its own record, not a conflict.
                assert_eq!(result, Ok(Registered::Replaced("tap.1.json".into())));
                register(&state, &tap, &[], LINUX, false).unwrap();
                continue;
            }
            let got = result.expect_err("refused");
            assert!(got.starts_with(&why), "{got} / {why}");
        }
        // Only the one record is there.
        let loaded = load_records(&state, &[], false).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].record, Ok(tap));
        assert_eq!(loaded[0].conflict, None);
    }

    /// A record managed elsewhere needs no unit type this platform knows: it is never touched.
    #[test]
    fn a_record_managed_elsewhere_needs_no_known_unit_type() {
        let (_s, state) = real_dir();
        let (_r, root) = real_dir();
        let r = with(&a_record("gateway", &root), |r| {
            r.managed_by = Some("self-update".into());
            r.unit = Some(Unit {
                unit_type: "windows-service".into(),
                name: Some("Prro".into()),
                label: None,
            });
        });
        assert!(register(&state, &r, &[], LINUX, false).is_ok());
    }

    /// Another record that cannot be read blocks a registration (its root is unknown); one
    /// that parsed but conflicts with a third still takes part with its known root.
    #[test]
    fn register_refuses_while_another_record_cannot_be_read() {
        let (_s, state) = real_dir();
        let (_r, roots) = real_dir();
        std::fs::create_dir_all(roots.join("a")).unwrap();
        write(&state, "broken.1.json", b"{");
        let got =
            register(&state, &a_record("a", &roots.join("a")), &[], LINUX, false).unwrap_err();
        assert!(
            got.starts_with("records/broken.1.json cannot be read (not a record"),
            "{got}"
        );
        std::fs::remove_file(state.join(RECORDS_DIR).join("broken.1.json")).unwrap();
        // Two records that conflict with each other (hand-made); a third inside one of them
        // is refused against it.
        std::fs::create_dir_all(roots.join("b/in")).unwrap();
        let x = a_record("x", &roots.join("b"));
        let y = a_record("y", &roots.join("b"));
        write(&state, "x.1.json", &x.to_json().unwrap());
        write(&state, "y.1.json", &y.to_json().unwrap());
        let got = register(
            &state,
            &a_record("z", &roots.join("b/in")),
            &[],
            LINUX,
            false,
        )
        .unwrap_err();
        assert!(got.starts_with("its root overlaps the root in"), "{got}");
        assert!(register(&state, &a_record("a", &roots.join("a")), &[], LINUX, false).is_ok());
    }

    #[test]
    fn forget_removes_the_record_of_an_id_and_instance_and_nothing_else() {
        let (_s, state) = real_dir();
        let (_r, roots) = real_dir();
        for d in ["t1", "t2"] {
            std::fs::create_dir_all(roots.join(d)).unwrap();
        }
        let t1 = a_record("tap", &roots.join("t1"));
        let t2 = with(&t1, |r| {
            r.instance = "2".into();
            r.root = roots.join("t2");
        });
        assert_eq!(forget(&state, "tap", "1"), Err("no record of tap 1".into()));
        register(&state, &t1, &[], LINUX, false).unwrap();
        register(&state, &t2, &[], LINUX, false).unwrap();
        // A newer installer's record, and a hand-named one, are forgotten by what they say.
        write(
            &state,
            "hand-made.json",
            br#"{"record_schema":9,"id":"tap","instance":"3"}"#,
        );
        write(
            &state,
            "default-instance.json",
            br#"{"record_schema":1,"id":"other"}"#,
        );
        write(&state, "garbage.json", b"{");
        assert_eq!(
            forget(&state, "tap", "3"),
            Ok(vec!["hand-made.json".into()])
        );
        assert_eq!(
            forget(&state, "other", "1"),
            Ok(vec!["default-instance.json".into()])
        );
        assert_eq!(forget(&state, "tap", "1"), Ok(vec!["tap.1.json".into()]));
        assert_eq!(forget(&state, "tap", "1"), Err("no record of tap 1".into()));
        assert_eq!(forget(&state, "tap", "9"), Err("no record of tap 9".into()));
        let left = load_records(&state, &[], false).unwrap();
        assert_eq!(
            left.iter().map(|l| l.file.as_str()).collect::<Vec<_>>(),
            vec!["garbage.json", "tap.2.json"]
        );
        for (id, instance) in [("../x", "1"), ("tap", "../1"), ("", "1"), ("tap", "")] {
            assert!(forget(&state, id, instance)
                .unwrap_err()
                .ends_with("an id and an instance are tokens of a-z, 0-9 and -"));
        }
    }

    #[test]
    fn a_file_name_is_id_dot_instance_dot_json() {
        assert_eq!(file_name("maria304-tap", "2"), "maria304-tap.2.json");
    }
}
