//! The release tool's side of the kit (design §3.2, §3.5, §9.4, §9.5) — for us, not for the
//! register PC; `examples/kit_release.rs` is its command line.
//!
//! * [`write_kit`] makes `kit.json` from a description: the files are hashed here (size and
//!   SHA-256), the serial is exactly one above the previous manifest of the channel (a larger
//!   step only when forced, never back, never more than a million, never near the top), each
//!   entry's one `build` comes from its variants' builds — which must all be the same (every
//!   platform of one number is built from one commit) — and the result is checked by THE SAME
//!   parser the update service reads it with ([`check_signable`]): what the parser would refuse
//!   is not written. `gates` and `confirm` are not filled in for anyone.
//! * [`sign_kit`] appends one `ed25519` line over the manifest's exact bytes to the signature
//!   file, after checking the manifest with the same parser — the way the gateway release
//!   tool's `countersign` works; the second key signs the same bytes with the same command.
//! * [`verify_kit`] says which keys of the trust root verify, and refuses below the threshold
//!   (two distinct keys) — the step "do not publish otherwise".
//!
//! The keys are the gateway's release keys (decision O2): `update_sign keygen` makes them and
//! `update_sign pubkey` prints a key file's public half.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use prro_release_trust::{
    fingerprint, parse_signature_file, public_key_of, sha256_file, sign_manifest,
    signature_verifies, to_hex, TrustRoot,
};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::kit::{parse_kit, verify, Components, Kit, KIT_SCHEMA};
use crate::names::fingerprint_of;
use crate::serial::next_serial;

/// The description a kit is made from, written by the person releasing:
///
/// ```json
/// { "kit": "0.2.5", "channel": "pilot", "notes": "…",
///   "updater": { "variants": { "<target>": { "build": "0.2.4+1a2b3c4d",
///                "file": "<the built file>", "path": "prro-updater.exe", "url": "…" } } },
///   "components": [
///     { "id": "webcheck-mirror", "kind": "unit", "gates": [], "confirm": "running",
///       "variants": { "<target>": { "build": "0.2.5+5e6f7a8b", "file": "<the built file>",
///                     "path": "prro-webcheck-mirror.exe" } } } ] }
/// ```
///
/// A component is written as its entry will read, except that each variant names its built
/// `file` and its `build` instead of a size, a SHA-256 and the entry's `build`. `file` is
/// relative to the description's folder unless absolute.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KitInput {
    kit: String,
    channel: String,
    #[serde(default)]
    notes: Option<String>,
    updater: UpdaterInput,
    components: Vec<serde_json::Map<String, Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdaterInput {
    variants: BTreeMap<String, VariantInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VariantInput {
    build: String,
    file: PathBuf,
    path: String,
    #[serde(default)]
    url: Option<String>,
}

/// What the manifest is written from: objects keep the order given (the manifest reads in a
/// fixed, human order; a `serde_json::Map` would sort it); values described by the person
/// releasing are written as they are.
enum Out {
    Plain(Value),
    Object(Vec<(String, Out)>),
    Array(Vec<Out>),
}

impl Serialize for Out {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Out::Plain(value) => value.serialize(serializer),
            Out::Object(members) => {
                let mut map = serializer.serialize_map(Some(members.len()))?;
                for (name, value) in members {
                    map.serialize_entry(name, value)?;
                }
                map.end()
            }
            Out::Array(items) => items.serialize(serializer),
        }
    }
}

fn object(members: Vec<(&str, Out)>) -> Out {
    Out::Object(
        members
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
    )
}

fn plain(value: impl Into<Value>) -> Out {
    Out::Plain(value.into())
}

/// The header of the last published manifest of a channel: what the next serial is counted
/// from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Previous {
    pub channel: String,
    pub serial: u64,
}

/// The previous manifest's channel and serial, read with the same parser.
pub fn previous_of(bytes: &[u8]) -> Result<Previous, String> {
    let kit = parse_kit(bytes).map_err(|e| format!("the previous manifest: {e}"))?;
    Ok(Previous {
        channel: kit.channel,
        serial: kit.serial,
    })
}

/// Can this manifest be signed? The update service's own parser, and every entry read — an
/// entry the parser would refuse on a PC is a release mistake, refused here.
pub fn check_signable(bytes: &[u8]) -> Result<Kit, String> {
    let kit = parse_kit(bytes).map_err(|e| e.to_string())?;
    match &kit.components {
        Components::NewerSchema(schema) => Err(format!(
            "kit_schema {schema}: this release tool writes and checks kit_schema {KIT_SCHEMA}"
        )),
        Components::Read(entries) => {
            let refusals: Vec<String> = entries
                .iter()
                .filter_map(|e| {
                    e.descriptor.as_ref().err().map(|why| {
                        format!(
                            "entry {} ({}): refused: {why}",
                            e.position,
                            e.id.as_deref().unwrap_or("no id")
                        )
                    })
                })
                .collect();
            if refusals.is_empty() {
                Ok(kit)
            } else {
                Err(refusals.join("; "))
            }
        }
    }
}

/// The files of a `variants` description, hashed: their one build, and the manifest's
/// `variants` object. Builds that differ between platforms are refused.
fn variants_out(
    what: &str,
    variants: &BTreeMap<String, VariantInput>,
    base: &Path,
) -> Result<(String, Out), String> {
    let mut builds: Vec<&str> = variants.values().map(|v| v.build.as_str()).collect();
    builds.sort_unstable();
    builds.dedup();
    let build = match builds.as_slice() {
        [one] => one.to_string(),
        [] => return Err(format!("{what}: no variant, so no build")),
        several => {
            return Err(format!(
                "{what}: its variants carry different builds ({}; fingerprints {}): every \
                 platform of one number is built from one commit",
                several.join(", "),
                several
                    .iter()
                    .map(|b| fingerprint_of(b))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    };
    let mut out = Vec::new();
    for (key, v) in variants {
        let file = if v.file.is_absolute() {
            v.file.clone()
        } else {
            base.join(&v.file)
        };
        let size = std::fs::metadata(&file)
            .map_err(|e| format!("{what}, variant {key}: {}: {e}", file.display()))?
            .len();
        let sha256 = sha256_file(&file)
            .map_err(|e| format!("{what}, variant {key}: {}: {e}", file.display()))?;
        let mut members = vec![
            ("path", plain(v.path.clone())),
            ("size", plain(size)),
            ("sha256", plain(to_hex(&sha256))),
        ];
        if let Some(url) = &v.url {
            members.push(("url", plain(url.clone())));
        }
        out.push((key.clone(), object(members)));
    }
    Ok((build, Out::Object(out)))
}

/// The fields of an entry in the order the manifest writes them (others follow, `variants`
/// last).
const ENTRY_ORDER: &[&str] = &[
    "id",
    "kind",
    "build",
    "gates",
    "confirm",
    "beat_secs",
    "confirm_secs",
    "may_kill",
];

/// One component's entry from its description.
fn entry_out(
    position: usize,
    mut input: serde_json::Map<String, Value>,
    base: &Path,
) -> Result<Out, String> {
    let what = match input.get("id").and_then(Value::as_str) {
        Some(id) => format!("component {id}"),
        None => format!("component #{position}"),
    };
    if input.contains_key("build") {
        return Err(format!(
            "{what}: build is taken from its variants' builds; the description names it per variant"
        ));
    }
    let mut members: Vec<(String, Out)> = Vec::new();
    // No `variants`: written as described — the parser says what is missing.
    let variants = match input.remove("variants") {
        None => None,
        Some(value) => {
            let described: BTreeMap<String, VariantInput> =
                serde_json::from_value(value).map_err(|e| format!("{what}: variants: {e}"))?;
            let (build, variants) = variants_out(&what, &described, base)?;
            input.insert("build".into(), Value::from(build));
            Some(variants)
        }
    };
    for name in ENTRY_ORDER {
        if let Some(value) = input.remove(*name) {
            members.push((name.to_string(), Out::Plain(value)));
        }
    }
    members.extend(
        input
            .into_iter()
            .map(|(name, value)| (name, Out::Plain(value))),
    );
    if let Some(variants) = variants {
        members.push(("variants".into(), variants));
    }
    Ok(Out::Object(members))
}

/// Make a kit manifest's bytes from a description (module docs). `base` is the folder relative
/// `file` paths are taken from; `previous` the last published manifest of the channel (`None`:
/// its first release); `issued_at` the time written (for people; never compared).
pub fn write_kit(
    description: &[u8],
    base: &Path,
    previous: Option<&Previous>,
    requested_serial: Option<u64>,
    force: bool,
    issued_at: &str,
) -> Result<(Vec<u8>, Kit), String> {
    let input: KitInput =
        serde_json::from_slice(description).map_err(|e| format!("the description: {e}"))?;
    if let Some(previous) = previous {
        if previous.channel != input.channel {
            return Err(format!(
                "the previous manifest is of the channel {:?}, this kit of {:?}: the serial is \
                 counted per channel",
                previous.channel, input.channel
            ));
        }
    }
    let serial = next_serial(previous.map(|p| p.serial), requested_serial, force)?;
    let (updater_build, updater_variants) =
        variants_out("the update service", &input.updater.variants, base)?;
    let components = input
        .components
        .into_iter()
        .enumerate()
        .map(|(i, c)| entry_out(i + 1, c, base))
        .collect::<Result<Vec<_>, _>>()?;
    let mut header = vec![
        ("kit_schema", plain(KIT_SCHEMA)),
        ("kit", plain(input.kit)),
        ("channel", plain(input.channel)),
        ("serial", plain(serial)),
        ("issued_at", plain(issued_at)),
    ];
    if let Some(notes) = input.notes {
        header.push(("notes", plain(notes)));
    }
    header.push((
        "updater",
        object(vec![
            ("build", plain(updater_build)),
            ("variants", updater_variants),
        ]),
    ));
    header.push(("components", Out::Array(components)));
    let mut bytes = serde_json::to_vec_pretty(&object(header)).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    let kit = check_signable(&bytes).map_err(|why| format!("not written: {why}"))?;
    Ok((bytes, kit))
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Sign a kit manifest's exact bytes: one `ed25519` line appended to `append` (created when
/// absent). The manifest is read and never written; it must pass [`check_signable`] first.
pub fn sign_kit(
    key: &Path,
    manifest: &Path,
    append: &Path,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let pkcs8 = read(key)?;
    let public = public_key_of(&pkcs8).map_err(|e| format!("{}: {e}", key.display()))?;
    let bytes = read(manifest)?;
    let kit = check_signable(&bytes)
        .map_err(|why| format!("{}: {why}; nothing was signed", manifest.display()))?;
    let line = sign_manifest(&pkcs8, &bytes)?;
    if !signature_verifies(&public, &bytes, &line) {
        return Err("the signature just made does not verify".into());
    }
    let existing = match std::fs::read(append) {
        Ok(existing) => existing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("{}: {e}", append.display())),
    };
    if !existing.is_empty() {
        parse_signature_file(&existing).map_err(|e| {
            format!(
                "{}: {e}; not a signature file, nothing was appended",
                append.display()
            )
        })?;
    }
    // A file that does not end its last line gets the `\n` first: one more line, never a
    // longer one.
    let mut added = Vec::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        added.push(b'\n');
    }
    added.extend_from_slice(line.as_bytes());
    let after =
        parse_signature_file(&[existing.as_slice(), added.as_slice()].concat()).map_err(|e| {
            format!(
                "{}: with one more line: {e}; nothing was appended",
                append.display()
            )
        })?;
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(append)
        .and_then(|mut f| f.write_all(&added).and_then(|()| f.sync_all()))
        .map_err(|e| format!("{}: {e}", append.display()))?;
    out.push(format!(
        "{}: one ed25519 line appended, by key {}, over the exact bytes of {} (kit {} channel {} \
         serial {}, {} bytes); the manifest was not written",
        append.display(),
        fingerprint(&public),
        manifest.display(),
        kit.kit,
        kit.channel,
        kit.serial,
        bytes.len()
    ));
    out.push(format!(
        "{} now has {} line(s)",
        append.display(),
        after.lines.len() + after.ignored
    ));
    Ok(())
}

/// Which keys of `root` verify a kit manifest's signature file, and is it enough — then the
/// manifest read as the update service reads it. Refused (an error) below the threshold or
/// when any entry would be refused.
pub fn verify_kit(
    root: &TrustRoot,
    manifest: &Path,
    signature_file: &Path,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let bytes = read(manifest)?;
    let sig = read(signature_file)?;
    out.push(format!(
        "trust root: {} - {} key(s), {} distinct needed",
        if root.is_rehearsal() {
            "REHEARSAL (PRRO_TEST_RELEASE_ROOT, a test build)"
        } else {
            "compiled in"
        },
        root.keys().len(),
        root.threshold()
    ));
    let file = parse_signature_file(&sig)
        .map_err(|e| format!("{}: {e}: refused", signature_file.display()))?;
    let verification = root.verify(&bytes, &file.lines);
    for key in root.keys() {
        out.push(format!(
            "key {}: {}",
            fingerprint(key),
            if verification.verified_keys().contains(key) {
                "verifies"
            } else {
                "does not verify"
            }
        ));
    }
    let verified =
        verify(&bytes, &sig, root).map_err(|e| format!("refused: {}: {e}", manifest.display()))?;
    let kit = check_signable(verified.bytes())
        .map_err(|why| format!("refused: {}: {why}", manifest.display()))?;
    out.push(format!(
        "accepted: {} distinct keys of the trust root verify ({} needed); kit {} channel {} \
         serial {}",
        verified.distinct_keys(),
        verified.threshold(),
        kit.kit,
        kit.channel,
        kit.serial
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kit::tests::{key, signed_by};
    use crate::kit::{read_kit, Confirm, Gate};
    use serde_json::json;

    const ISSUED: &str = "2027-01-15T18:00:00Z";

    struct Release {
        dir: tempfile::TempDir,
    }

    impl Release {
        fn new() -> Self {
            let r = Release {
                dir: tempfile::tempdir().unwrap(),
            };
            r.file("dist/updater", b"updater bytes");
            r.file("dist/mirror-i686.exe", b"mirror for i686");
            r.file("dist/mirror-x64.exe", b"mirror for x64");
            r
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let p = self.dir.path().join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, bytes).unwrap();
            p
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn write(&self, d: &Value, previous: Option<&Previous>) -> Result<(Vec<u8>, Kit), String> {
            write_kit(
                &serde_json::to_vec(d).unwrap(),
                self.dir.path(),
                previous,
                None,
                false,
                ISSUED,
            )
        }
    }

    fn description() -> Value {
        json!({
            "kit": "0.2.5", "channel": "pilot", "notes": "two fixes",
            "updater": { "variants": {
                "x86_64-unknown-linux-gnu": { "build": "0.2.4+1a2b3c4d", "file": "dist/updater", "path": "prro-updater" } } },
            "components": [ {
                "id": "webcheck-mirror", "kind": "unit", "gates": [], "confirm": "running",
                "variants": {
                    "i686-win7-windows-gnu": { "build": "0.2.5+5e6f7a8b", "file": "dist/mirror-i686.exe",
                                               "path": "prro-webcheck-mirror.exe", "url": "mirror-i686.exe" },
                    "x86_64-pc-windows-gnu": { "build": "0.2.5+5e6f7a8b", "file": "dist/mirror-x64.exe",
                                               "path": "prro-webcheck-mirror.exe" } } } ]
        })
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::Digest;
        to_hex(&sha2::Sha256::digest(bytes))
    }

    /// A kit is written from its description: the files hashed, one build per entry, the
    /// header in order, and it reads back through the update service's parser.
    #[test]
    fn a_kit_is_written_from_its_description_and_reads_back() {
        let r = Release::new();
        let (bytes, kit) = r.write(&description(), None).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(
            text.starts_with("{\n  \"kit_schema\": 1,\n  \"kit\": \"0.2.5\",\n  \"channel\": \"pilot\",\n  \"serial\": 1,\n  \"issued_at\": \"2027-01-15T18:00:00Z\",\n  \"notes\": \"two fixes\",\n  \"updater\": {\n    \"build\": \"0.2.4+1a2b3c4d\""),
            "{text}"
        );
        assert!(text.ends_with("}\n"));
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        let e = &v["components"][0];
        assert_eq!(e["build"], json!("0.2.5+5e6f7a8b"));
        assert_eq!(
            e["variants"]["i686-win7-windows-gnu"],
            json!({"path": "prro-webcheck-mirror.exe", "size": 15,
                   "sha256": sha(b"mirror for i686"), "url": "mirror-i686.exe"})
        );
        assert_eq!(
            e["variants"]["x86_64-pc-windows-gnu"],
            json!({"path": "prro-webcheck-mirror.exe", "size": 14, "sha256": sha(b"mirror for x64")})
        );
        assert_eq!(
            v["updater"]["variants"]["x86_64-unknown-linux-gnu"]["sha256"],
            json!(sha(b"updater bytes"))
        );
        // The entry reads id, kind, build, gates, confirm ... variants, in that order (in the
        // written text, after the header's own `variants`).
        let entry_text = &text[text.find("\"components\"").unwrap()..];
        let at = |s: &str| entry_text.find(s).unwrap_or_else(|| panic!("{s}"));
        let order = [
            "\"id\": \"webcheck-mirror\"",
            "\"kind\": \"unit\"",
            "\"build\": \"0.2.5+5e6f7a8b\"",
            "\"gates\": []",
            "\"confirm\": \"running\"",
            "\"variants\": {",
            "\"path\": \"prro-webcheck-mirror.exe\"",
            "\"size\": 15",
            "\"url\": \"mirror-i686.exe\"",
        ];
        for pair in order.windows(2) {
            assert!(at(pair[0]) < at(pair[1]), "{pair:?} in {entry_text}");
        }
        assert_eq!(kit.serial, 1);
        let Components::Read(entries) = &kit.components else {
            panic!()
        };
        let d = entries[0].descriptor.as_ref().unwrap();
        assert_eq!(
            (d.gates.clone(), d.confirm),
            (Vec::<Gate>::new(), Confirm::Running)
        );
        assert_eq!(check_signable(&bytes), Ok(kit));
    }

    /// The serial: exactly one above the previous manifest of the channel; a forced jump
    /// within its bounds; a previous manifest of another channel refused.
    #[test]
    fn the_serial_is_one_above_the_previous_manifest_of_the_channel() {
        let r = Release::new();
        let (first, _) = r.write(&description(), None).unwrap();
        let previous = previous_of(&first).unwrap();
        assert_eq!(
            previous,
            Previous {
                channel: "pilot".into(),
                serial: 1
            }
        );
        let (second, kit) = r.write(&description(), Some(&previous)).unwrap();
        assert_eq!(kit.serial, 2);
        assert_eq!(previous_of(&second).unwrap().serial, 2);
        let d = serde_json::to_vec(&description()).unwrap();
        let p40 = Previous {
            channel: "pilot".into(),
            serial: 40,
        };
        assert_eq!(
            write_kit(&d, r.dir.path(), Some(&p40), Some(41), false, ISSUED)
                .unwrap()
                .1
                .serial,
            41
        );
        assert!(
            write_kit(&d, r.dir.path(), Some(&p40), Some(43), false, ISSUED)
                .unwrap_err()
                .contains("is not one above the last published (40)")
        );
        assert_eq!(
            write_kit(&d, r.dir.path(), Some(&p40), Some(43), true, ISSUED)
                .unwrap()
                .1
                .serial,
            43
        );
        assert!(
            write_kit(&d, r.dir.path(), Some(&p40), Some(1_000_041), true, ISSUED)
                .unwrap_err()
                .contains("at most 1000000")
        );
        let other = Previous {
            channel: "production".into(),
            serial: 7,
        };
        assert!(
            write_kit(&d, r.dir.path(), Some(&other), None, false, ISSUED)
                .unwrap_err()
                .starts_with(
                    "the previous manifest is of the channel \"production\", this kit of \"pilot\""
                )
        );
        assert!(previous_of(b"{}")
            .unwrap_err()
            .starts_with("the previous manifest: "));
    }

    /// A different fingerprint (or number) per platform within one entry — or in the update
    /// service's own variants — is refused, naming the builds.
    #[test]
    fn different_builds_per_platform_are_refused() {
        let r = Release::new();
        let mut d = description();
        d["components"][0]["variants"]["x86_64-pc-windows-gnu"]["build"] = json!("0.2.5+99999999");
        let why = r.write(&d, None).unwrap_err();
        assert!(
            why.starts_with("component webcheck-mirror: its variants carry different builds (0.2.5+5e6f7a8b, 0.2.5+99999999; fingerprints 5e6f7a8b, 99999999)"),
            "{why}"
        );
        let mut d = description();
        d["updater"]["variants"]["i686-win7-windows-gnu"] =
            json!({"build": "0.2.3+1a2b3c4d", "file": "dist/updater", "path": "prro-updater.exe"});
        assert!(r
            .write(&d, None)
            .unwrap_err()
            .starts_with("the update service: its variants carry different builds"));
        // Three variants, two builds: still refused (the builds are compared as a set).
        let mut d = description();
        d["components"][0]["variants"]["aarch64-linux"] =
            json!({"build": "0.2.5+11111111", "file": "dist/updater", "path": "m"});
        d["components"][0]["variants"]["zz-target"] =
            json!({"build": "0.2.5+5e6f7a8b", "file": "dist/updater", "path": "m"});
        assert!(r
            .write(&d, None)
            .unwrap_err()
            .contains("carry different builds"));
        let mut d = description();
        d["updater"]["variants"] = json!({});
        assert_eq!(
            r.write(&d, None).unwrap_err(),
            "the update service: no variant, so no build"
        );
    }

    /// What the parser refuses is not written: `gates` or `confirm` missing, `ready` without
    /// `may_kill`, a reserved word, a bad path, a duplicate id. Nothing is filled in.
    #[test]
    fn what_the_parser_refuses_is_not_written() {
        type Edit = Box<dyn Fn(&mut Value)>;
        let r = Release::new();
        let cases: Vec<(Edit, &str)> = vec![
            (Box::new(|d| { d["components"][0].as_object_mut().unwrap().remove("gates"); }), "entry 1 (webcheck-mirror): refused: gates is required"),
            (Box::new(|d| { d["components"][0].as_object_mut().unwrap().remove("confirm"); }), "entry 1 (webcheck-mirror): refused: confirm is required"),
            (Box::new(|d| { d["components"][0]["confirm"] = json!("ready"); }), "refused: confirm ready requires may_kill: true"),
            (Box::new(|d| { d["components"][0]["kind"] = json!("session"); }), "refused: the kind session is reserved"),
            (Box::new(|d| { d["components"][0]["requires"] = json!([]); }), "refused: requires is not supported by this build"),
            (Box::new(|d| { d["components"][0]["variants"]["i686-win7-windows-gnu"]["path"] = json!("../x.exe"); }), "refused: variant i686-win7-windows-gnu: the path \"../x.exe\""),
            (Box::new(|d| { d["components"][0]["variants"]["i686-win7-windows-gnu"]["url"] = json!("https://host/x"); }), "is not a bare file name"),
            (Box::new(|d| { let e = d["components"][0].clone(); d["components"].as_array_mut().unwrap().push(e); }), "entry 2 (webcheck-mirror): refused: the kit lists the id webcheck-mirror more than once"),
            (Box::new(|d| { d["channel"] = json!("Pilot"); }), "the kit manifest's channel: \"Pilot\" is not a token"),
            (Box::new(|d| { d["kit"] = json!("0.2"); }), "the kit manifest's kit: \"0.2\" is not a MAJOR.MINOR.PATCH number"),
            (Box::new(|d| { d["updater"]["variants"]["x86_64-unknown-linux-gnu"]["path"] = json!("/abs"); }), "the kit manifest's updater: variant x86_64-unknown-linux-gnu: the path \"/abs\""),
        ];
        for (edit, why) in cases {
            let mut d = description();
            edit(&mut d);
            let got = r.write(&d, None).unwrap_err();
            assert!(got.starts_with("not written: "), "{got}");
            assert!(got.contains(why), "{got} / {why}");
        }
    }

    /// The description's own mistakes: an unknown member, a build at the entry, a variant
    /// without its file, a file that is not there.
    #[test]
    fn the_descriptions_own_mistakes_are_refused() {
        let r = Release::new();
        let mut d = description();
        d["future"] = json!(1);
        assert!(r
            .write(&d, None)
            .unwrap_err()
            .starts_with("the description: unknown field `future`"));
        let mut d = description();
        d["components"][0]["build"] = json!("0.2.5+5e6f7a8b");
        assert!(r
            .write(&d, None)
            .unwrap_err()
            .starts_with("component webcheck-mirror: build is taken from its variants' builds"));
        let mut d = description();
        d["components"][0]["variants"]["x86_64-pc-windows-gnu"]
            .as_object_mut()
            .unwrap()
            .remove("file");
        assert!(r
            .write(&d, None)
            .unwrap_err()
            .starts_with("component webcheck-mirror: variants: missing field `file`"));
        let mut d = description();
        d["components"][0]["variants"]["x86_64-pc-windows-gnu"]["file"] = json!("dist/absent.exe");
        let why = r.write(&d, None).unwrap_err();
        assert!(
            why.starts_with("component webcheck-mirror, variant x86_64-pc-windows-gnu: "),
            "{why}"
        );
        assert!(why.contains("absent.exe"), "{why}");
        // An entry without an id is named by its position; without variants it is written as
        // described and the parser refuses it.
        let mut d = description();
        d["components"][0].as_object_mut().unwrap().remove("id");
        d["components"][0]["build"] = json!("x");
        assert!(r
            .write(&d, None)
            .unwrap_err()
            .starts_with("component #1: build is taken"));
        let mut d = description();
        d["components"][0]
            .as_object_mut()
            .unwrap()
            .remove("variants");
        assert!(r
            .write(&d, None)
            .unwrap_err()
            .contains("refused: build is required"));
        // An absolute `file` is taken as it is.
        let mut d = description();
        let abs = r.file("elsewhere/m.exe", b"abs");
        d["components"][0]["variants"]["x86_64-pc-windows-gnu"]["file"] =
            json!(abs.display().to_string());
        let (bytes, _) = r.write(&d, None).unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            v["components"][0]["variants"]["x86_64-pc-windows-gnu"]["size"],
            json!(3)
        );
    }

    /// Two keys sign the same bytes, each appending one line; the manifest is never touched;
    /// with both the update service reads it, with one it refuses.
    #[test]
    fn two_keys_sign_the_same_bytes_and_the_update_service_reads_them() {
        let r = Release::new();
        let (bytes, _) = r.write(&description(), None).unwrap();
        let manifest = r.file("out/kit.json", &bytes);
        let sig = r.path("out/kit.json.sig");
        let (a, b, c) = (key(), key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public, c.public]);
        let ka = r.file("a.key", &a.pkcs8);
        let kb = r.file("b.key", &b.pkcs8);
        let mut out = Vec::new();
        sign_kit(&ka, &manifest, &sig, &mut out).unwrap();
        assert!(
            out[0].contains(&format!("by key {}", fingerprint(&a.public))),
            "{out:?}"
        );
        assert!(
            out[0].contains("kit 0.2.5 channel pilot serial 1"),
            "{out:?}"
        );
        assert_eq!(out[1], format!("{} now has 1 line(s)", sig.display()));
        let one_line = std::fs::read(&sig).unwrap();
        assert_eq!(one_line, signed_by(&[&a], &bytes));
        let mut out = Vec::new();
        let refused = verify_kit(&root, &manifest, &sig, &mut out).unwrap_err();
        assert_eq!(
            refused,
            format!(
                "refused: {}: not enough signatures: 1 distinct key(s) of the trust root verify, 2 needed",
                manifest.display()
            )
        );
        assert_eq!(out[1], format!("key {}: verifies", fingerprint(&a.public)));
        assert_eq!(
            out[2],
            format!("key {}: does not verify", fingerprint(&b.public))
        );
        let mut out = Vec::new();
        sign_kit(&kb, &manifest, &sig, &mut out).unwrap();
        assert_eq!(out[1], format!("{} now has 2 line(s)", sig.display()));
        assert_eq!(
            std::fs::read(&manifest).unwrap(),
            bytes,
            "the manifest is never written"
        );
        let sig_bytes = std::fs::read(&sig).unwrap();
        assert_eq!(sig_bytes, signed_by(&[&a, &b], &bytes));
        let mut out = Vec::new();
        verify_kit(&root, &manifest, &sig, &mut out).unwrap();
        assert_eq!(
            out.last().unwrap(),
            "accepted: 2 distinct keys of the trust root verify (2 needed); kit 0.2.5 channel pilot serial 1"
        );
        assert!(out[0].starts_with("trust root: REHEARSAL"));
        let (kit, _) = read_kit(&bytes, &sig_bytes, &root, "pilot").unwrap();
        assert_eq!(kit.serial, 1);
        // The same key signing again counts once.
        sign_kit(&ka, &manifest, &sig, &mut Vec::new()).unwrap();
        let root_ac = TrustRoot::rehearsal(vec![a.public, c.public]);
        assert!(verify_kit(&root_ac, &manifest, &sig, &mut Vec::new())
            .unwrap_err()
            .contains("1 distinct key(s)"));
    }

    /// The signer refuses a manifest the parser refuses, a file that is not a signature file,
    /// and a seventeenth line; a last line without its newline gets one first.
    #[test]
    fn signing_refuses_what_must_not_be_signed() {
        let r = Release::new();
        let a = key();
        let ka = r.file("a.key", &a.pkcs8);
        let bad = r.file("bad.json", br#"{"kit_schema":1}"#);
        let sig = r.path("bad.json.sig");
        let why = sign_kit(&ka, &bad, &sig, &mut Vec::new()).unwrap_err();
        assert!(why.ends_with("; nothing was signed"), "{why}");
        assert!(!sig.exists());
        let (bytes, _) = r.write(&description(), None).unwrap();
        let manifest = r.file("kit.json", &bytes);
        let not_sig = r.file("kit.json.sig", b"hello world\n");
        assert!(sign_kit(&ka, &manifest, &not_sig, &mut Vec::new())
            .unwrap_err()
            .ends_with("not a signature file, nothing was appended"));
        let line = sign_manifest(&a.pkcs8, &bytes).unwrap();
        let full = r.file("kit.json.sig", line.repeat(16).as_bytes());
        assert!(sign_kit(&ka, &manifest, &full, &mut Vec::new())
            .unwrap_err()
            .contains("with one more line"));
        assert_eq!(std::fs::read(&full).unwrap(), line.repeat(16).as_bytes());
        let unended = r.file("kit.json.sig", line.trim_end().as_bytes());
        let b = key();
        let kb = r.file("b.key", &b.pkcs8);
        sign_kit(&kb, &manifest, &unended, &mut Vec::new()).unwrap();
        assert_eq!(
            std::fs::read(&unended).unwrap(),
            signed_by(&[&a, &b], &bytes)
        );
        let not_a_key = r.file("x.key", b"not a key");
        assert!(sign_kit(&not_a_key, &manifest, &unended, &mut Vec::new()).is_err());
    }

    /// Only a signature file that is ABSENT is started anew. One that is there and cannot be
    /// read is an error and is left as it is: taking it for absent would append a line to a
    /// file nobody looked at — past its sixteen lines, or onto something that is no signature
    /// file at all.
    #[cfg(unix)]
    #[test]
    fn a_signature_file_that_cannot_be_read_is_not_taken_for_an_absent_one() {
        use std::os::unix::fs::PermissionsExt;
        let r = Release::new();
        let a = key();
        let ka = r.file("a.key", &a.pkcs8);
        let (bytes, _) = r.write(&description(), None).unwrap();
        let manifest = r.file("kit.json", &bytes);
        // Write-only: it can be appended to and cannot be read.
        let unreadable = r.file("kit.json.sig", b"hello world\n");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o200)).unwrap();
        let why = sign_kit(&ka, &manifest, &unreadable, &mut Vec::new()).unwrap_err();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            why.starts_with(&format!("{}: ", unreadable.display())),
            "{why}"
        );
        assert_eq!(std::fs::read(&unreadable).unwrap(), b"hello world\n");
        // And the absent one is created with its one line.
        let absent = r.path("absent.sig");
        sign_kit(&ka, &manifest, &absent, &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read(&absent).unwrap(), signed_by(&[&a], &bytes));
    }

    /// The verifier also refuses a manifest whose signatures are enough but an entry of which
    /// the update service would refuse, and a signature file that is not one.
    #[test]
    fn verifying_refuses_a_refused_entry_and_a_bad_signature_file() {
        let r = Release::new();
        let (a, b) = (key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public]);
        let mut v: Value =
            serde_json::from_slice(&r.write(&description(), None).unwrap().0).unwrap();
        v["components"][0]["gates"] = json!("idle");
        let bytes = serde_json::to_vec(&v).unwrap();
        let manifest = r.file("kit.json", &bytes);
        let sig = r.file("kit.json.sig", &signed_by(&[&a, &b], &bytes));
        assert!(verify_kit(&root, &manifest, &sig, &mut Vec::new())
            .unwrap_err()
            .contains("entry 1 (webcheck-mirror): refused: gates is not a list"));
        let bad = r.file("bad.sig", b"\n");
        assert!(verify_kit(&root, &manifest, &bad, &mut Vec::new())
            .unwrap_err()
            .ends_with(": refused"));
        let mut newer = v.clone();
        newer["kit_schema"] = json!(2);
        assert_eq!(
            check_signable(&serde_json::to_vec(&newer).unwrap()),
            Err("kit_schema 2: this release tool writes and checks kit_schema 1".into())
        );
    }
}
