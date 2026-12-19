//! The plan, as this slice has it (design §18.1, §3.3, §6.2, §8): for every installed copy a
//! record names, the SHA-256 of its file against the one the kit lists, and the row a person
//! reads — the kit's name for the build on disk beside the build the kit means. Nothing here
//! acts: no file is written, no unit is stopped or started. A pure function of the kit, the
//! records, the platform and the hashes (the hash function is a parameter).
//!
//! What is installed is told by **the SHA-256 of the installed file** (§3.3), never by a
//! version or a heartbeat. A component the kit lists and no record names is `not installed
//! here` (D3); a record the kit does not name is `unlisted`, left as it is (§11.3); a record
//! `managed_by` something else is compared and reported, never written (§4.5).

use std::path::{Path, PathBuf};

use prro_release_trust::to_hex;

use crate::kit::{Components, Confirm, Descriptor, Entry, Gate, Updater};
use crate::record::{Loaded, RECORDS_DIR};

/// What the plan needs to know about the platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    /// The `unit.type` values this platform's service manager has.
    pub unit_types: &'static [&'static str],
    /// The variant a record without one is (the update service's own target).
    pub own_target: String,
}

/// The state of one row (§6.2, §4.5 — the subset a build that only looks can reach).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The installed file is the one the kit lists.
    Current,
    /// The installed file differs from the one the kit lists (this build replaces nothing).
    Behind,
    /// Managed elsewhere (§4.5): compared and reported, never written.
    Managed { by: String, matching: bool },
    /// Not touched, and why.
    Refused(String),
    /// The kit lists it; no record names it (D3).
    NotInstalledHere,
    /// A record the kit does not name (§11.3).
    Unlisted,
}

/// One row: one installed copy (`component`, `instance`) — or one entry of the kit that no
/// record names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub component: String,
    pub instance: String,
    /// The kit's name for the file on disk when the kit lists its hash, else
    /// `sha256:<first 16 hex digits>`; `-` when no file was looked at.
    pub build: String,
    /// The build the kit means; `-` when the kit means none (unlisted, or not read).
    pub wanted: String,
    pub state: State,
    /// Does the row come from a record (an installed copy)?
    pub has_record: bool,
}

/// The plan: one row per installed copy and per unmatched entry, in (component, instance)
/// order, and whether the site has converged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub rows: Vec<Row>,
    /// Every listed component with a record is current, or managed elsewhere and matching
    /// (§6.2). A record that cannot be read, or is refused, counts against it.
    pub converged: bool,
}

/// The installed file of a variant: the record's root joined with the descriptor's `/`-
/// separated path (whose segments the parser has already checked, §9.2).
pub fn installed_path(root: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(root.to_path_buf(), |p, segment| p.join(segment))
}

/// Make the plan.
pub fn plan(
    components: &Components,
    records: &[Loaded],
    platform: &Platform,
    hash: &mut dyn FnMut(&Path) -> Result<[u8; 32], String>,
) -> Plan {
    let mut rows: Vec<Row> = records
        .iter()
        .map(|loaded| record_row(components, loaded, platform, hash))
        .collect();
    if let Components::Read(entries) = components {
        for entry in entries {
            let named = entry.id.as_ref().is_some_and(|id| {
                records
                    .iter()
                    .any(|l| l.record.as_ref().is_ok_and(|r| &r.id == id))
            });
            if !named {
                rows.push(entry_row(entry));
            }
        }
    }
    rows.sort_by(|a, b| (&a.component, &a.instance).cmp(&(&b.component, &b.instance)));
    let converged = rows
        .iter()
        .filter(|row| row.has_record && row.state != State::Unlisted)
        .all(|row| {
            matches!(
                row.state,
                State::Current | State::Managed { matching: true, .. }
            )
        });
    Plan { rows, converged }
}

/// The row of an entry no record names.
fn entry_row(entry: &Entry) -> Row {
    match &entry.descriptor {
        Ok(d) => Row {
            component: d.id.clone(),
            instance: "-".into(),
            build: "-".into(),
            wanted: d.build.clone(),
            state: State::NotInstalledHere,
            has_record: false,
        },
        Err(why) => Row {
            component: entry
                .id
                .clone()
                .unwrap_or_else(|| format!("#{}", entry.position)),
            instance: "-".into(),
            build: "-".into(),
            wanted: "-".into(),
            state: State::Refused(why.clone()),
            has_record: false,
        },
    }
}

/// The row of one record.
fn record_row(
    components: &Components,
    loaded: &Loaded,
    platform: &Platform,
    hash: &mut dyn FnMut(&Path) -> Result<[u8; 32], String>,
) -> Row {
    let (component, instance) = match &loaded.record {
        Ok(r) => (r.id.clone(), r.instance.clone()),
        Err(_) => ("-".to_string(), "-".to_string()),
    };
    let row = |build: String, wanted: String, state: State| Row {
        component: component.clone(),
        instance: instance.clone(),
        build,
        wanted,
        state,
        has_record: true,
    };
    let refused = |wanted: &str, why: String| row("-".into(), wanted.into(), State::Refused(why));
    let record = match &loaded.record {
        Ok(record) => record,
        Err(why) => return refused("-", format!("{RECORDS_DIR}/{}: {why}", loaded.file)),
    };
    if let Some(why) = &loaded.conflict {
        return refused("-", format!("{RECORDS_DIR}/{}: {why}", loaded.file));
    }
    let entries = match components {
        Components::Read(entries) => entries,
        Components::NewerSchema(schema) => {
            return refused(
                "-",
                format!("the kit's schema {schema} is newer than this build reads"),
            )
        }
    };
    let Some(entry) = entries
        .iter()
        .find(|e| e.id.as_deref() == Some(record.id.as_str()))
    else {
        return row("-".into(), "-".into(), State::Unlisted);
    };
    let d: &Descriptor = match &entry.descriptor {
        Ok(d) => d,
        Err(why) => return refused("-", why.clone()),
    };
    let wanted = d.build.as_str();
    let managed_by = record.managed_by.clone();
    if managed_by.is_none() {
        let unit_type = record.unit.as_ref().map_or("", |u| u.unit_type.as_str());
        if !platform.unit_types.contains(&unit_type) {
            return refused(
                wanted,
                format!("the unit type {unit_type} is not supported here"),
            );
        }
    }
    let variant = record
        .variant
        .clone()
        .unwrap_or_else(|| platform.own_target.clone());
    let Some(file) = d.variants.get(&variant) else {
        return refused(
            wanted,
            format!("the kit lists no file for the variant {variant}"),
        );
    };
    // A gate or a confirmation that needs a closed heartbeat cannot do without one (§5.2,
    // §3.2). Whether the record's heartbeat IS closed is checked by the build that gates on it.
    if managed_by.is_none() && record.heartbeat.is_none() {
        if d.gates.contains(&Gate::Idle) {
            return refused(
                wanted,
                "the idle gate needs a closed heartbeat; the record names none".into(),
            );
        }
        if d.confirm == Confirm::Ready {
            return refused(
                wanted,
                "confirm ready needs a closed heartbeat; the record names none".into(),
            );
        }
    }
    let path = installed_path(&record.root, &file.path);
    let installed = match hash(&path) {
        Ok(installed) => installed,
        Err(e) => {
            return refused(
                wanted,
                format!("the installed file {}: {e}", path.display()),
            )
        }
    };
    let matching = installed == file.sha256;
    let build = if matching {
        d.build.clone()
    } else {
        format!("sha256:{}", &to_hex(&installed)[..16])
    };
    let state = match managed_by {
        Some(by) => State::Managed { by, matching },
        None if matching => State::Current,
        None => State::Behind,
    };
    row(build, wanted.into(), state)
}

/// The update service's own build in the kit line (§3.4, §8): the kit's name for this
/// program's file when the kit lists that hash for this program's target, else the hash's own
/// name (`-` when the file could not be read); beside it the build the kit means for this
/// target (`-` when the kit lists no file for it).
pub fn updater_shown(
    updater: &Updater,
    own_target: &str,
    own_hash: Option<[u8; 32]>,
) -> (String, String) {
    let file = updater.variants.get(own_target);
    let wanted = file.map_or("-".to_string(), |_| updater.build.clone());
    let shown = match own_hash {
        None => "-".to_string(),
        Some(hash) if file.is_some_and(|f| f.sha256 == hash) => updater.build.clone(),
        Some(hash) => format!("sha256:{}", &to_hex(&hash)[..16]),
    };
    (shown, wanted)
}

/// `key=value`, the value bare when it is plain (letters, digits and `. _ : + / -`), quoted
/// and escaped otherwise.
pub fn field(key: &str, value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:+/-".contains(c));
    if plain {
        format!("{key}={value}")
    } else {
        format!("{key}={value:?}")
    }
}

impl Row {
    /// The row as one line of text.
    pub fn line(&self) -> String {
        let state = match &self.state {
            State::Current => field("state", "current"),
            State::Behind => field("state", "behind"),
            State::Managed { by, matching: true } => {
                field("state", &format!("managed elsewhere ({by})"))
            }
            State::Managed {
                by,
                matching: false,
            } => field("state", &format!("behind (managed elsewhere: {by})")),
            State::Refused(why) => {
                format!("{} {}", field("state", "refused"), field("reason", why))
            }
            State::NotInstalledHere => field("state", "not installed here"),
            State::Unlisted => field("state", "unlisted"),
        };
        format!(
            "{} {} {} {} {state}",
            field("component", &self.component),
            field("instance", &self.instance),
            field("build", &self.build),
            field("wanted", &self.wanted),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kit::tests::{a_manifest, an_entry, HEX};
    use crate::kit::{parse_kit, Kit};
    use crate::names::sha256_from_hex;
    use crate::record::{Record, Unit};
    use serde_json::{json, Value};
    use std::collections::HashMap;

    const TARGET: &str = "i686-win7-windows-gnu";
    const OTHER: [u8; 32] = [0x3f; 32];

    fn platform() -> Platform {
        Platform {
            unit_types: &["windows-service"],
            own_target: TARGET.into(),
        }
    }

    fn kit(entries: Vec<Value>) -> Kit {
        parse_kit(&serde_json::to_vec(&a_manifest(entries)).unwrap()).unwrap()
    }

    fn entry(id: &str, edit: impl FnOnce(&mut Value)) -> Value {
        let mut e = an_entry();
        e["id"] = json!(id);
        edit(&mut e);
        e
    }

    fn record(id: &str, instance: &str) -> Record {
        Record {
            id: id.into(),
            instance: instance.into(),
            kind: "unit".into(),
            root: PathBuf::from(format!("/roots/{id}-{instance}")),
            variant: None,
            unit: Some(Unit {
                unit_type: "windows-service".into(),
                name: Some("Svc".into()),
                label: None,
            }),
            heartbeat: None,
            managed_by: None,
        }
    }

    fn loaded(r: Record) -> Loaded {
        Loaded {
            file: format!("{}.{}.json", r.id, r.instance),
            record: Ok(r),
            conflict: None,
        }
    }

    /// A hash function over a table of files; a file not in it is missing.
    fn files(table: &[(&str, [u8; 32])]) -> impl FnMut(&Path) -> Result<[u8; 32], String> {
        let table: HashMap<PathBuf, [u8; 32]> =
            table.iter().map(|(p, h)| (PathBuf::from(p), *h)).collect();
        move |p: &Path| table.get(p).copied().ok_or_else(|| "missing".to_string())
    }

    fn kit_hash() -> [u8; 32] {
        sha256_from_hex(HEX).unwrap()
    }

    fn the_plan(kit: &Kit, records: Vec<Loaded>, table: &[(&str, [u8; 32])]) -> Plan {
        plan(&kit.components, &records, &platform(), &mut files(table))
    }

    fn one_row(kit: &Kit, r: Record, table: &[(&str, [u8; 32])]) -> Row {
        let p = the_plan(kit, vec![loaded(r)], table);
        assert_eq!(p.rows.len(), 1, "{:?}", p.rows);
        p.rows.into_iter().next().unwrap()
    }

    const FILE: &str = "/roots/webcheck-mirror-1/prro-webcheck-mirror.exe";

    /// The installed hash equals the kit's → current, under the kit's build name; differs →
    /// behind, under the hash's own name. Converged only when current.
    #[test]
    fn current_and_behind_by_the_installed_files_hash() {
        let k = kit(vec![an_entry()]);
        let p = the_plan(
            &k,
            vec![loaded(record("webcheck-mirror", "1"))],
            &[(FILE, kit_hash())],
        );
        assert_eq!(
            p.rows,
            vec![Row {
                component: "webcheck-mirror".into(),
                instance: "1".into(),
                build: "0.2.5+5e6f7a8b".into(),
                wanted: "0.2.5+5e6f7a8b".into(),
                state: State::Current,
                has_record: true,
            }]
        );
        assert!(p.converged);
        let p = the_plan(
            &k,
            vec![loaded(record("webcheck-mirror", "1"))],
            &[(FILE, OTHER)],
        );
        assert_eq!(p.rows[0].build, "sha256:3f3f3f3f3f3f3f3f");
        assert_eq!(p.rows[0].wanted, "0.2.5+5e6f7a8b");
        assert_eq!(p.rows[0].state, State::Behind);
        assert!(!p.converged);
    }

    /// The file is the record's root joined with the descriptor's path, segment by segment.
    #[test]
    fn the_installed_file_is_the_root_joined_with_the_path() {
        assert_eq!(
            installed_path(Path::new("/r"), "bin/sub/x.exe"),
            Path::new("/r").join("bin").join("sub").join("x.exe")
        );
        let k = kit(vec![entry("webcheck-mirror", |e| {
            e["variants"][TARGET]["path"] = json!("bin/m.exe");
        })]);
        let row = one_row(
            &k,
            record("webcheck-mirror", "1"),
            &[("/roots/webcheck-mirror-1/bin/m.exe", kit_hash())],
        );
        assert_eq!(row.state, State::Current);
    }

    /// Managed elsewhere: compared and reported — matching, or behind — never refused for its
    /// unit type, its heartbeat or anything a build that acts would need.
    #[test]
    fn managed_elsewhere_is_compared_and_reported() {
        let k = kit(vec![entry("gateway", |e| {
            e["confirm"] = json!("ready");
            e["may_kill"] = json!(true);
            e["gates"] = json!(["idle"]);
        })]);
        let mut r = record("gateway", "1");
        r.managed_by = Some("self-update".into());
        r.unit.as_mut().unwrap().unit_type = "systemd".into();
        let file = "/roots/gateway-1/prro-webcheck-mirror.exe";
        let p = the_plan(&k, vec![loaded(r.clone())], &[(file, kit_hash())]);
        assert_eq!(
            p.rows[0].state,
            State::Managed {
                by: "self-update".into(),
                matching: true
            }
        );
        assert_eq!(p.rows[0].build, "0.2.5+5e6f7a8b");
        assert!(p.converged);
        let p = the_plan(&k, vec![loaded(r)], &[(file, OTHER)]);
        assert_eq!(
            p.rows[0].state,
            State::Managed {
                by: "self-update".into(),
                matching: false
            }
        );
        assert_eq!(p.rows[0].build, "sha256:3f3f3f3f3f3f3f3f");
        assert!(!p.converged);
    }

    /// The kit lists it, no record names it: not installed here — the kit's build is shown,
    /// and it does not count against convergence. A record the kit does not name: unlisted,
    /// nothing looked at, not counted either.
    #[test]
    fn not_installed_here_and_unlisted() {
        let k = kit(vec![an_entry()]);
        let p = the_plan(&k, vec![loaded(record("tls-bridge", "1"))], &[]);
        assert_eq!(
            p.rows,
            vec![
                Row {
                    component: "tls-bridge".into(),
                    instance: "1".into(),
                    build: "-".into(),
                    wanted: "-".into(),
                    state: State::Unlisted,
                    has_record: true,
                },
                Row {
                    component: "webcheck-mirror".into(),
                    instance: "-".into(),
                    build: "-".into(),
                    wanted: "0.2.5+5e6f7a8b".into(),
                    state: State::NotInstalledHere,
                    has_record: false,
                },
            ]
        );
        assert!(p.converged);
        // No records, no entries: converged (nothing to be behind).
        assert!(the_plan(&kit(vec![]), vec![], &[]).converged);
    }

    /// Two instances of one component are two rows, judged each by its own file.
    #[test]
    fn two_instances_are_two_rows() {
        let k = kit(vec![an_entry()]);
        let p = the_plan(
            &k,
            vec![
                loaded(record("webcheck-mirror", "2")),
                loaded(record("webcheck-mirror", "1")),
            ],
            &[
                (FILE, kit_hash()),
                ("/roots/webcheck-mirror-2/prro-webcheck-mirror.exe", OTHER),
            ],
        );
        assert_eq!(
            p.rows
                .iter()
                .map(|r| (r.instance.as_str(), &r.state))
                .collect::<Vec<_>>(),
            vec![("1", &State::Current), ("2", &State::Behind)]
        );
        assert!(!p.converged);
    }

    /// Every refusal on a record's way, each with its reason, and each counted against
    /// convergence.
    #[test]
    fn every_refusal_on_the_way_to_a_comparison() {
        let k = kit(vec![an_entry()]);
        let wanted = "0.2.5+5e6f7a8b";
        let base = record("webcheck-mirror", "1");
        let cases: Vec<(Record, &str, String)> = vec![
            (
                {
                    let mut r = base.clone();
                    r.unit.as_mut().unwrap().unit_type = "systemd".into();
                    r
                },
                wanted,
                "the unit type systemd is not supported here".into(),
            ),
            (
                {
                    let mut r = base.clone();
                    r.variant = Some("x86_64-pc-windows-gnu".into());
                    r
                },
                wanted,
                "the kit lists no file for the variant x86_64-pc-windows-gnu".into(),
            ),
            (
                {
                    let mut r = base.clone();
                    r.root = PathBuf::from("/elsewhere");
                    r
                },
                wanted,
                format!(
                    "the installed file {}: missing",
                    Path::new("/elsewhere")
                        .join("prro-webcheck-mirror.exe")
                        .display()
                ),
            ),
        ];
        for (r, want_wanted, why) in cases {
            let p = the_plan(&k, vec![loaded(r)], &[(FILE, kit_hash())]);
            assert_eq!(p.rows[0].state, State::Refused(why));
            assert_eq!(p.rows[0].wanted, want_wanted);
            assert_eq!(p.rows[0].build, "-");
            assert!(!p.converged);
        }
        // The record's own variant is used when it names one the kit has.
        let mut r = base.clone();
        r.variant = Some(TARGET.into());
        assert_eq!(one_row(&k, r, &[(FILE, kit_hash())]).state, State::Current);
    }

    /// A record that cannot be read, or that the set rules refuse, is refused naming its
    /// file; a refused entry refuses the record of its id.
    #[test]
    fn a_refused_record_or_entry_refuses_the_row() {
        let k = kit(vec![
            an_entry(),
            entry("tls-bridge", |e| {
                e["gates"] = json!(null);
            }),
        ]);
        let unreadable = Loaded {
            file: "x.json".into(),
            record: Err("not a record: EOF".into()),
            conflict: None,
        };
        let mut conflicting = loaded(record("webcheck-mirror", "1"));
        conflicting.conflict = Some("its root overlaps the root in y.json".into());
        let p = the_plan(
            &k,
            vec![unreadable, conflicting, loaded(record("tls-bridge", "1"))],
            &[(FILE, kit_hash())],
        );
        assert_eq!(
            p.rows,
            vec![
                Row {
                    component: "-".into(),
                    instance: "-".into(),
                    build: "-".into(),
                    wanted: "-".into(),
                    state: State::Refused("records/x.json: not a record: EOF".into()),
                    has_record: true,
                },
                Row {
                    component: "tls-bridge".into(),
                    instance: "1".into(),
                    build: "-".into(),
                    wanted: "-".into(),
                    state: State::Refused("gates is not a list".into()),
                    has_record: true,
                },
                Row {
                    component: "webcheck-mirror".into(),
                    instance: "1".into(),
                    build: "-".into(),
                    wanted: "-".into(),
                    state: State::Refused(
                        "records/webcheck-mirror.1.json: its root overlaps the root in y.json"
                            .into()
                    ),
                    has_record: true,
                },
            ]
        );
        assert!(!p.converged);
    }

    /// The idle gate and the ready confirmation need a heartbeat in the record; with one the
    /// comparison is made.
    #[test]
    fn idle_and_ready_need_a_heartbeat_in_the_record() {
        let idle = kit(vec![entry("webcheck-mirror", |e| {
            e["gates"] = json!([{"quiet": "between_shifts"}, "idle"]);
        })]);
        let ready = kit(vec![entry("webcheck-mirror", |e| {
            e["confirm"] = json!("ready");
            e["may_kill"] = json!(true);
        })]);
        let quiet_only = kit(vec![entry("webcheck-mirror", |e| {
            e["gates"] = json!([{"quiet": "between_shifts"}]);
        })]);
        let r = record("webcheck-mirror", "1");
        let ok = [(FILE, kit_hash())];
        assert_eq!(
            one_row(&idle, r.clone(), &ok).state,
            State::Refused("the idle gate needs a closed heartbeat; the record names none".into())
        );
        assert_eq!(
            one_row(&ready, r.clone(), &ok).state,
            State::Refused("confirm ready needs a closed heartbeat; the record names none".into())
        );
        assert_eq!(one_row(&quiet_only, r.clone(), &ok).state, State::Current);
        let mut with_beat = r;
        with_beat.heartbeat = Some(PathBuf::from("/beats/m.json"));
        assert_eq!(one_row(&idle, with_beat.clone(), &ok).state, State::Current);
        assert_eq!(one_row(&ready, with_beat, &ok).state, State::Current);
    }

    /// A kit of a newer schema: every record is refused (its components were not read), no
    /// entry rows.
    #[test]
    fn a_newer_kit_schema_refuses_every_record() {
        let p = plan(
            &Components::NewerSchema(2),
            &[loaded(record("webcheck-mirror", "1"))],
            &platform(),
            &mut files(&[(FILE, kit_hash())]),
        );
        assert_eq!(p.rows.len(), 1);
        assert_eq!(
            p.rows[0].state,
            State::Refused("the kit's schema 2 is newer than this build reads".into())
        );
        assert!(!p.converged);
    }

    /// An entry refused without a usable id is shown by its position; one with an id by it.
    #[test]
    fn a_refused_entry_without_a_record_is_shown() {
        let k = kit(vec![
            json!("not an object"),
            entry("tls-bridge", |e| {
                e["confirm"] = json!("ready");
            }),
        ]);
        let p = the_plan(&k, vec![], &[]);
        assert_eq!(
            p.rows
                .iter()
                .map(|r| (r.component.as_str(), &r.state))
                .collect::<Vec<_>>(),
            vec![
                ("#1", &State::Refused("the entry is not an object".into())),
                (
                    "tls-bridge",
                    &State::Refused(
                        "confirm ready requires may_kill: true (a stop that is bounded)".into()
                    )
                ),
            ]
        );
        assert!(p.converged, "entries without records do not count");
    }

    /// The update service's own row: its file's hash against the kit's for its own target.
    #[test]
    fn the_update_service_is_named_by_its_own_files_hash() {
        let k = kit(vec![]);
        let linux = "x86_64-unknown-linux-gnu";
        let build = "0.2.4+1a2b3c4d".to_string();
        assert_eq!(
            updater_shown(&k.updater, linux, Some(kit_hash())),
            (build.clone(), build.clone())
        );
        assert_eq!(
            updater_shown(&k.updater, linux, Some(OTHER)),
            ("sha256:3f3f3f3f3f3f3f3f".to_string(), build.clone())
        );
        assert_eq!(
            updater_shown(&k.updater, linux, None),
            ("-".to_string(), build)
        );
        assert_eq!(
            updater_shown(&k.updater, TARGET, Some(kit_hash())),
            ("sha256:5e5e5e5e5e5e5e5e".to_string(), "-".to_string())
        );
    }

    #[test]
    fn a_field_is_bare_when_plain_and_quoted_otherwise() {
        assert_eq!(field("k", "0.2.5+5e6f7a8b"), "k=0.2.5+5e6f7a8b");
        assert_eq!(field("k", "a_b-c:d/e"), "k=a_b-c:d/e");
        assert_eq!(field("k", "A9"), "k=A9");
        assert_eq!(field("k", ""), "k=\"\"");
        assert_eq!(field("k", "not installed here"), "k=\"not installed here\"");
        assert_eq!(field("k", "a\"b"), "k=\"a\\\"b\"");
        assert_eq!(field("k", "C:\\x"), "k=\"C:\\\\x\"");
        assert_eq!(field("k", "#1"), "k=\"#1\"");
        assert_eq!(field("k", "a=b"), "k=\"a=b\"");
    }

    /// Each state as a person reads it.
    #[test]
    fn each_state_is_one_line() {
        let row = |state: State| Row {
            component: "maria304-tap".into(),
            instance: "2".into(),
            build: "sha256:3f9a3f9a3f9a3f9a".into(),
            wanted: "0.2.3+77aa00bb".into(),
            state,
            has_record: true,
        };
        let head =
            "component=maria304-tap instance=2 build=sha256:3f9a3f9a3f9a3f9a wanted=0.2.3+77aa00bb";
        for (state, tail) in [
            (State::Current, "state=current"),
            (State::Behind, "state=behind"),
            (
                State::Managed {
                    by: "package".into(),
                    matching: true,
                },
                "state=\"managed elsewhere (package)\"",
            ),
            (
                State::Managed {
                    by: "package".into(),
                    matching: false,
                },
                "state=\"behind (managed elsewhere: package)\"",
            ),
            (
                State::Refused("the unit type systemd is not supported here".into()),
                "state=refused reason=\"the unit type systemd is not supported here\"",
            ),
            (State::NotInstalledHere, "state=\"not installed here\""),
            (State::Unlisted, "state=unlisted"),
        ] {
            assert_eq!(row(state).line(), format!("{head} {tail}"));
        }
    }
}
