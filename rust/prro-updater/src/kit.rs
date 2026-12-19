//! The kit manifest (design `2026-12-19-component-updates.md` §3, §15): `kit.json` and its
//! signature file `kit.json.sig`.
//!
//! The order is the design's and nothing reads a field before it: the size cap, then the
//! signature file ([`prro_release_trust::parse_signature_file`]), then the trust root — at
//! least its threshold of DISTINCT keys must verify the exact bytes ([`verify`]) — and only
//! then is a single byte parsed as JSON ([`read_kit`]). The parser is crate-private apart from
//! that path; the release tool (same crate) runs it over what it is about to sign.
//!
//! **The header** (frozen with this slice, §15) is read leniently — an unknown member is
//! ignored — but every member it names must be well formed: `kit_schema` (a whole number from
//! 1), `kit` (`X.Y.Z`, shown, never compared), `channel` (must equal the configured channel),
//! `serial` (1 … 2^53 − 1, the only order), `issued_at` (RFC 3339, never compared), optional
//! `expires_at` (RFC 3339; honoured: past it nothing new is installed from the manifest),
//! `updater` (`build`, `variants[*].{path,size,sha256,url}`; unknown members ignored there too).
//!
//! **The components** are read only when `kit_schema` is the one this build knows (1); a
//! higher schema is for a newer update service (§3.4) and its components are not read at all.
//! Each entry fails closed ON ITS OWN (§3.5): an unknown field, kind or gate, a missing
//! `gates` or `confirm`, `confirm: "ready"` without `may_kill: true`, a malformed value, a
//! forbidden path, a `url` that is not a bare name, a reserved word (appendix A: the kinds
//! `session` and `files`, the layout `tree`, the gate `host_closed`; `install`; `requires`,
//! reserved with its shape and not supported by this build), a member named twice — that entry
//! is refused with its reason and the others are read. Every entry whose `id` another entry
//! also has is refused.

use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset, Utc};
use prro_release_trust::{parse_signature_file, SignatureFileRefusal, TrustRoot, Version};

use crate::json::{self, first_duplicate, member, Json};
use crate::names::{
    build_problem, is_token, is_variant, path_problem, sha256_from_hex, url_problem,
};

/// Largest kit manifest: 256 KiB (§3.2).
pub const MAX_KIT_BYTES: usize = 256 * 1024;

/// The `kit_schema` whose components this build reads.
pub const KIT_SCHEMA: u64 = 1;

/// The largest serial: 2^53 − 1 (a whole number every JSON reader holds exactly).
pub const SERIAL_MAX: u64 = (1 << 53) - 1;

/// A component's heartbeat period when the descriptor names none (§3.2).
pub const DEFAULT_BEAT_SECS: u64 = 60;

/// How long a restarted unit has to prove itself when the descriptor names none (§3.2).
pub const DEFAULT_CONFIRM_SECS: u64 = 120;

/// The longest hold a `held` gate may ask for (§5.4: a lease of at most 30 s).
pub const MAX_HELD_SECS: u64 = 30;

/// Why a kit manifest is refused as a whole.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KitRefusal {
    #[error("the kit manifest has {0} bytes; a kit manifest has at most {MAX_KIT_BYTES}")]
    TooLarge(usize),
    #[error("the signature file: {0}")]
    Signature(SignatureFileRefusal),
    #[error(
        "not enough signatures: {found} distinct key(s) of the trust root verify, {needed} needed"
    )]
    NotEnoughSignatures { found: usize, needed: usize },
    #[error("the kit manifest is not JSON: {0}")]
    NotJson(String),
    #[error("the kit manifest is not a JSON object")]
    NotAnObject,
    #[error("the kit manifest names the member {0:?} twice")]
    DuplicateMember(String),
    #[error("the kit manifest has no {0}")]
    Missing(&'static str),
    #[error("the kit manifest's {field}: {why}")]
    Malformed { field: &'static str, why: String },
    #[error("the kit manifest is for the channel {kit:?}; this PC follows {configured:?}")]
    WrongChannel { kit: String, configured: String },
}

fn malformed(field: &'static str, why: impl Into<String>) -> KitRefusal {
    KitRefusal::Malformed {
        field,
        why: why.into(),
    }
}

/// The bytes of a kit manifest whose signatures passed: the only way to [`read_kit`]'s parser
/// from outside this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified<'a> {
    bytes: &'a [u8],
    distinct_keys: usize,
    threshold: usize,
}

impl Verified<'_> {
    /// The manifest's exact bytes.
    pub fn bytes(&self) -> &[u8] {
        self.bytes
    }

    /// How many distinct keys of the trust root verify them.
    pub fn distinct_keys(&self) -> usize {
        self.distinct_keys
    }

    /// How many were needed.
    pub fn threshold(&self) -> usize {
        self.threshold
    }
}

/// The size cap, then the signature file, then the trust root — no byte is parsed as JSON.
pub fn verify<'a>(
    bytes: &'a [u8],
    signature_file: &[u8],
    root: &TrustRoot,
) -> Result<Verified<'a>, KitRefusal> {
    if bytes.len() > MAX_KIT_BYTES {
        return Err(KitRefusal::TooLarge(bytes.len()));
    }
    let file = parse_signature_file(signature_file).map_err(KitRefusal::Signature)?;
    let verification = root.verify(bytes, &file.lines);
    if !verification.is_enough() {
        return Err(KitRefusal::NotEnoughSignatures {
            found: verification.distinct_keys(),
            needed: verification.threshold(),
        });
    }
    Ok(Verified {
        bytes,
        distinct_keys: verification.distinct_keys(),
        threshold: verification.threshold(),
    })
}

/// Verify (signatures first, [`verify`]), then parse, then the channel: a manifest of another
/// channel than this PC's is refused (D7).
pub fn read_kit<'a>(
    bytes: &'a [u8],
    signature_file: &[u8],
    root: &TrustRoot,
    configured_channel: &str,
) -> Result<(Kit, Verified<'a>), KitRefusal> {
    let verified = verify(bytes, signature_file, root)?;
    let kit = parse_kit(verified.bytes)?;
    if kit.channel != configured_channel {
        return Err(KitRefusal::WrongChannel {
            kit: kit.channel,
            configured: configured_channel.to_string(),
        });
    }
    Ok((kit, verified))
}

/// A kit manifest that parsed (its entries may still be refused one by one).
#[derive(Debug, Clone, PartialEq)]
pub struct Kit {
    pub kit_schema: u64,
    pub kit: Version,
    pub channel: String,
    pub serial: u64,
    pub issued_at: String,
    pub expires_at: Option<DateTime<FixedOffset>>,
    pub updater: Updater,
    pub components: Components,
}

impl Kit {
    /// Past `expires_at` (strictly after it): nothing new is installed from this manifest
    /// (§3.2, §9.8). No `expires_at`: never.
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|t| now > t)
    }
}

/// The update service's own build in the header (§3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Updater {
    pub build: String,
    pub variants: BTreeMap<String, FileRef>,
}

/// One file: where it goes below the component's root, its size and SHA-256, and the bare
/// name it is fetched under beside the manifest (default: the SHA-256's hex).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    pub path: String,
    pub size: u64,
    pub sha256: [u8; 32],
    pub url: Option<String>,
}

/// The components, or why they were not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Components {
    /// `kit_schema` 1: every entry, each read or refused on its own.
    Read(Vec<Entry>),
    /// A higher `kit_schema`: for a newer update service; not read.
    NewerSchema(u64),
}

/// One entry of `components`: its position (from 1), its `id` when it has a usable one, and
/// the descriptor — or the reason it is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub position: usize,
    pub id: Option<String>,
    pub descriptor: Result<Descriptor, String>,
}

/// One component's signed "what" (§3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    pub id: String,
    pub kind: Kind,
    pub build: String,
    pub variants: BTreeMap<String, FileRef>,
    pub gates: Vec<Gate>,
    pub confirm: Confirm,
    pub beat_secs: u64,
    pub confirm_secs: u64,
    pub may_kill: bool,
}

/// The one kind `kit_schema` 1 defines (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Unit,
}

/// A gate (§5.2). `[]` is no gate, written out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Idle,
    Quiet(QuietLevel),
    /// Reserved with its shape (§5.4): seconds, 1 … [`MAX_HELD_SECS`].
    Held(u64),
}

/// The level of a `quiet` gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuietLevel {
    BetweenDocuments,
    BetweenShifts,
}

/// What proves a new build after its restart (§3.2, §5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    Running,
    Ready,
}

fn required<'a>(members: &'a [(String, Json)], name: &'static str) -> Result<&'a Json, KitRefusal> {
    member(members, name).ok_or(KitRefusal::Missing(name))
}

fn text<'a>(members: &'a [(String, Json)], name: &'static str) -> Result<&'a str, KitRefusal> {
    required(members, name)?
        .as_str()
        .ok_or_else(|| malformed(name, "is not text"))
}

fn rfc3339(name: &'static str, value: &str) -> Result<DateTime<FixedOffset>, KitRefusal> {
    DateTime::parse_from_rfc3339(value)
        .map_err(|_| malformed(name, format!("{value:?} is not an RFC 3339 time")))
}

/// Parse a kit manifest's bytes. Crate-private: from outside, only through [`read_kit`]
/// (signatures first); inside, the release tool checks what it is about to sign.
pub(crate) fn parse_kit(bytes: &[u8]) -> Result<Kit, KitRefusal> {
    let document = json::parse(bytes).map_err(KitRefusal::NotJson)?;
    let top = document.as_object().ok_or(KitRefusal::NotAnObject)?;
    if let Some(name) = first_duplicate(top) {
        return Err(KitRefusal::DuplicateMember(name.to_string()));
    }
    let kit_schema = required(top, "kit_schema")?
        .as_u64()
        .filter(|n| *n >= 1)
        .ok_or_else(|| malformed("kit_schema", "is not a whole number from 1"))?;
    let kit_text = text(top, "kit")?;
    let kit = kit_text.parse::<Version>().map_err(|_| {
        malformed(
            "kit",
            format!("{kit_text:?} is not a MAJOR.MINOR.PATCH number"),
        )
    })?;
    let channel = text(top, "channel")?;
    if !is_token(channel) {
        return Err(malformed(
            "channel",
            format!("{channel:?} is not a token of a-z, 0-9 and -"),
        ));
    }
    let serial = required(top, "serial")?
        .as_u64()
        .filter(|n| (1..=SERIAL_MAX).contains(n))
        .ok_or_else(|| {
            malformed(
                "serial",
                format!("is not a whole number from 1 to {SERIAL_MAX}"),
            )
        })?;
    let issued_at = text(top, "issued_at")?;
    rfc3339("issued_at", issued_at)?;
    let expires_at = match member(top, "expires_at") {
        None => None,
        Some(value) => {
            let value = value
                .as_str()
                .ok_or_else(|| malformed("expires_at", "is not text"))?;
            Some(rfc3339("expires_at", value)?)
        }
    };
    let updater = parse_updater(required(top, "updater")?)?;
    let components = if kit_schema == KIT_SCHEMA {
        Components::Read(parse_components(required(top, "components")?)?)
    } else {
        Components::NewerSchema(kit_schema)
    };
    Ok(Kit {
        kit_schema,
        kit,
        channel: channel.to_string(),
        serial,
        issued_at: issued_at.to_string(),
        expires_at,
        updater,
        components,
    })
}

/// The `updater` header: `build` and `variants`, unknown members ignored (§3.4, §15).
fn parse_updater(value: &Json) -> Result<Updater, KitRefusal> {
    let members = value
        .as_object()
        .ok_or_else(|| malformed("updater", "is not an object"))?;
    if let Some(name) = first_duplicate(members) {
        return Err(malformed(
            "updater",
            format!("names the member {name:?} twice"),
        ));
    }
    let build = member(members, "build")
        .ok_or_else(|| malformed("updater", "has no build"))?
        .as_str()
        .ok_or_else(|| malformed("updater", "build is not text"))?;
    if let Some(why) = build_problem(build) {
        return Err(malformed("updater", why));
    }
    let variants =
        member(members, "variants").ok_or_else(|| malformed("updater", "has no variants"))?;
    let variants = parse_variants(variants, false).map_err(|why| malformed("updater", why))?;
    Ok(Updater {
        build: build.to_string(),
        variants,
    })
}

/// A `variants` object: each key a variant token, each value one file. `strict`: an unknown
/// member of a file refuses it (a component entry); otherwise it is ignored (the header).
fn parse_variants(value: &Json, strict: bool) -> Result<BTreeMap<String, FileRef>, String> {
    let members = value.as_object().ok_or("variants is not an object")?;
    if let Some(name) = first_duplicate(members) {
        return Err(format!("variants names {name:?} twice"));
    }
    let mut out = BTreeMap::new();
    for (key, file) in members {
        if !is_variant(key) {
            return Err(format!(
                "the variant key {key:?} is not a token of a-z, 0-9, _, . and -"
            ));
        }
        let file = parse_file_ref(file, strict).map_err(|why| format!("variant {key}: {why}"))?;
        out.insert(key.clone(), file);
    }
    Ok(out)
}

/// One file of a variant (§3.2): `path` (§9.2), `size`, `sha256`, optional `url` (a bare name).
fn parse_file_ref(value: &Json, strict: bool) -> Result<FileRef, String> {
    let members = value.as_object().ok_or("the file is not an object")?;
    if let Some(name) = first_duplicate(members) {
        return Err(format!("the member {name:?} appears twice"));
    }
    if strict {
        if let Some((name, _)) = members
            .iter()
            .find(|(name, _)| !matches!(name.as_str(), "path" | "size" | "sha256" | "url"))
        {
            return Err(format!("unknown field {name:?}"));
        }
    }
    let path = member(members, "path")
        .ok_or("path is required")?
        .as_str()
        .ok_or("path is not text")?;
    if let Some(why) = path_problem(path) {
        return Err(why);
    }
    let size = member(members, "size")
        .ok_or("size is required")?
        .as_u64()
        .ok_or("size is not a whole number")?;
    let sha256 = member(members, "sha256")
        .ok_or("sha256 is required")?
        .as_str()
        .and_then(sha256_from_hex)
        .ok_or("sha256 is not 64 hex digits")?;
    let url = match member(members, "url") {
        None => None,
        Some(url) => {
            let url = url.as_str().ok_or("url is not text")?;
            if let Some(why) = url_problem(url) {
                return Err(why);
            }
            Some(url.to_string())
        }
    };
    Ok(FileRef {
        path: path.to_string(),
        size,
        sha256,
        url,
    })
}

fn parse_components(value: &Json) -> Result<Vec<Entry>, KitRefusal> {
    let Json::Array(items) = value else {
        return Err(malformed("components", "is not a list"));
    };
    let mut entries: Vec<Entry> = items
        .iter()
        .enumerate()
        .map(|(index, item)| parse_entry(index + 1, item))
        .collect();
    // Every entry whose id another entry has too is refused (§3.5).
    let ids: Vec<Option<String>> = entries.iter().map(|e| e.id.clone()).collect();
    for entry in &mut entries {
        if let Some(id) = &entry.id {
            let times = ids
                .iter()
                .filter(|other| other.as_deref() == Some(id))
                .count();
            if times > 1 {
                entry.descriptor = Err(format!("the kit lists the id {id} more than once"));
            }
        }
    }
    Ok(entries)
}

fn parse_entry(position: usize, item: &Json) -> Entry {
    let members = item.as_object();
    Entry {
        position,
        id: members.and_then(entry_id),
        descriptor: match members {
            Some(members) => parse_descriptor(members),
            None => Err("the entry is not an object".to_string()),
        },
    }
}

/// The entry's id, when it names exactly one `id` and that is a token — the id refusals and
/// records are matched by.
fn entry_id(members: &[(String, Json)]) -> Option<String> {
    let mut ids = members.iter().filter(|(name, _)| name == "id");
    let (_, first) = ids.next()?;
    if ids.next().is_some() {
        return None;
    }
    first.as_str().filter(|id| is_token(id)).map(str::to_string)
}

/// The fields of a `kit_schema` 1 entry.
const ENTRY_FIELDS: &[&str] = &[
    "id",
    "kind",
    "build",
    "variants",
    "gates",
    "confirm",
    "beat_secs",
    "confirm_secs",
    "may_kill",
    "retire",
];

const HOST_CLOSED_RESERVED: &str = "the gate host_closed is reserved, not part of kit_schema 1";

fn parse_descriptor(members: &[(String, Json)]) -> Result<Descriptor, String> {
    if let Some(name) = first_duplicate(members) {
        return Err(format!("the member {name:?} appears twice"));
    }
    let id = member(members, "id")
        .ok_or("id is required")?
        .as_str()
        .filter(|id| is_token(id))
        .ok_or("the id is not a token of a-z, 0-9 and -")?;
    for (name, value) in members {
        match name.as_str() {
            "requires" => return Err("requires is not supported by this build".into()),
            "install" => {
                return Err(
                    "install is reserved: putting a new program on a PC is not part of \
                     kit_schema 1"
                        .into(),
                )
            }
            "layout" if value.as_str() == Some("tree") => {
                return Err("the layout tree is reserved, not part of kit_schema 1".into())
            }
            "layout" => {
                return Err("layout is not a field of kit_schema 1 (a variant is one file)".into())
            }
            other if !ENTRY_FIELDS.contains(&other) => {
                return Err(format!("unknown field {other:?}"))
            }
            _ => {}
        }
    }
    let kind = match member(members, "kind").ok_or("kind is required")?.as_str() {
        Some("unit") => Kind::Unit,
        Some(reserved @ ("session" | "files")) => {
            return Err(format!(
                "the kind {reserved} is reserved, not part of kit_schema 1"
            ))
        }
        Some(other) => return Err(format!("unknown kind {other:?}")),
        None => return Err("kind is not text".into()),
    };
    if let Some(retire) = member(members, "retire") {
        match retire.as_bool() {
            None => return Err("retire is not true or false".into()),
            Some(true) => {
                return Err(
                    if member(members, "variants").is_some() || member(members, "build").is_some() {
                        "an entry with retire carries neither variants nor build".into()
                    } else {
                        "retire is not supported by this build".into()
                    },
                )
            }
            Some(false) => {}
        }
    }
    let build = member(members, "build")
        .ok_or("build is required")?
        .as_str()
        .ok_or("build is not text")?;
    if let Some(why) = build_problem(build) {
        return Err(why);
    }
    let variants = parse_variants(
        member(members, "variants").ok_or("variants is required")?,
        true,
    )?;
    let gates = match member(members, "gates") {
        None => return Err("gates is required: [] says no condition, deliberately".into()),
        Some(Json::Array(gates)) => gates
            .iter()
            .map(parse_gate)
            .collect::<Result<Vec<Gate>, String>>()?,
        Some(_) => return Err("gates is not a list".into()),
    };
    let confirm = match member(members, "confirm")
        .ok_or("confirm is required: running or ready, there is no default")?
        .as_str()
    {
        Some("running") => Confirm::Running,
        Some("ready") => Confirm::Ready,
        Some(other) => return Err(format!("unknown confirm {other:?} (running or ready)")),
        None => return Err("confirm is not text".into()),
    };
    let beat_secs = seconds(members, "beat_secs", DEFAULT_BEAT_SECS)?;
    let confirm_secs = seconds(members, "confirm_secs", DEFAULT_CONFIRM_SECS)?;
    let may_kill = match member(members, "may_kill") {
        None => false,
        Some(value) => value.as_bool().ok_or("may_kill is not true or false")?,
    };
    if confirm == Confirm::Ready && !may_kill {
        return Err("confirm ready requires may_kill: true (a stop that is bounded)".into());
    }
    Ok(Descriptor {
        id: id.to_string(),
        kind,
        build: build.to_string(),
        variants,
        gates,
        confirm,
        beat_secs,
        confirm_secs,
        may_kill,
    })
}

fn seconds(members: &[(String, Json)], name: &str, default: u64) -> Result<u64, String> {
    match member(members, name) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .filter(|secs| *secs >= 1)
            .ok_or_else(|| format!("{name} is a whole number of seconds, at least 1")),
    }
}

fn parse_gate(gate: &Json) -> Result<Gate, String> {
    match gate {
        Json::String(word) => match word.as_str() {
            "idle" => Ok(Gate::Idle),
            "host_closed" => Err(HOST_CLOSED_RESERVED.into()),
            other => Err(format!("unknown gate {other:?}")),
        },
        Json::Object(members) => {
            let [(name, value)] = members.as_slice() else {
                return Err("a gate object has exactly one member".into());
            };
            match name.as_str() {
                "quiet" => match value.as_str() {
                    Some("between_documents") => Ok(Gate::Quiet(QuietLevel::BetweenDocuments)),
                    Some("between_shifts") => Ok(Gate::Quiet(QuietLevel::BetweenShifts)),
                    _ => {
                        Err("the quiet gate's level is between_documents or between_shifts".into())
                    }
                },
                "held" => value
                    .as_u64()
                    .filter(|secs| (1..=MAX_HELD_SECS).contains(secs))
                    .map(Gate::Held)
                    .ok_or_else(|| {
                        format!(
                            "the held gate is a whole number of seconds from 1 to {MAX_HELD_SECS}"
                        )
                    }),
                "host_closed" => Err(HOST_CLOSED_RESERVED.into()),
                other => Err(format!("unknown gate {other:?}")),
            }
        }
        _ => Err("a gate is a word or an object of one member".into()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use prro_release_trust::{generate_key_pair, sign_manifest};
    use serde_json::{json, Value};

    pub(crate) const HEX: &str = "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";

    pub(crate) fn an_entry() -> Value {
        json!({
            "id": "webcheck-mirror", "kind": "unit", "build": "0.2.5+5e6f7a8b",
            "gates": [], "confirm": "running",
            "variants": { "i686-win7-windows-gnu": {
                "path": "prro-webcheck-mirror.exe", "size": 4194304, "sha256": HEX,
                "url": "mirror-5e6f7a8b-i686.exe" } }
        })
    }

    pub(crate) fn a_manifest(components: Vec<Value>) -> Value {
        json!({
            "kit_schema": 1, "kit": "0.2.5", "channel": "pilot", "serial": 41,
            "issued_at": "2027-01-15T18:00:00Z", "notes": "for people",
            "updater": { "build": "0.2.4+1a2b3c4d", "variants": {
                "x86_64-unknown-linux-gnu": { "path": "prro-updater", "size": 3000000, "sha256": HEX } } },
            "components": components
        })
    }

    fn parse_value(v: &Value) -> Result<Kit, KitRefusal> {
        parse_kit(&serde_json::to_vec(v).unwrap())
    }

    /// The descriptor of the one entry of a manifest made of `entry`.
    fn one(entry: Value) -> Result<Descriptor, String> {
        match parse_value(&a_manifest(vec![entry])).unwrap().components {
            Components::Read(mut entries) => entries.remove(0).descriptor,
            other => panic!("{other:?}"),
        }
    }

    /// `an_entry()` with `edit` applied to its object.
    fn edited(edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Value {
        let mut e = an_entry();
        edit(e.as_object_mut().unwrap());
        e
    }

    fn refused(entry: Value) -> String {
        one(entry).expect_err("refused")
    }

    pub(crate) struct Key {
        pub(crate) pkcs8: Vec<u8>,
        pub(crate) public: [u8; 32],
    }

    pub(crate) fn key() -> Key {
        let (pkcs8, public) = generate_key_pair().unwrap();
        Key { pkcs8, public }
    }

    /// The signature file of `keys` over `bytes`, one line each.
    pub(crate) fn signed_by(keys: &[&Key], bytes: &[u8]) -> Vec<u8> {
        keys.iter()
            .map(|k| sign_manifest(&k.pkcs8, bytes).unwrap())
            .collect::<String>()
            .into_bytes()
    }

    // ───────────────────────────── the order and the signatures ─────────────────────────────

    /// Two distinct keys of the root verify → read. The verification says how many.
    #[test]
    fn two_distinct_keys_of_the_root_read_the_manifest() {
        let (a, b, c) = (key(), key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public, c.public]);
        let bytes = serde_json::to_vec(&a_manifest(vec![an_entry()])).unwrap();
        for pair in [[&a, &b], [&a, &c], [&b, &c]] {
            let (kit, verified) =
                read_kit(&bytes, &signed_by(&pair, &bytes), &root, "pilot").unwrap();
            assert_eq!(kit.serial, 41);
            assert_eq!((verified.distinct_keys(), verified.threshold()), (2, 2));
            assert_eq!(verified.bytes(), &bytes[..]);
        }
        let (_, all) = read_kit(&bytes, &signed_by(&[&a, &b, &c], &bytes), &root, "pilot").unwrap();
        assert_eq!(all.distinct_keys(), 3);
    }

    /// The threshold: one key, one key twice, a key outside the root, or lines of an unknown
    /// algorithm next to one key — not enough. Nothing is parsed: the bytes here are not
    /// even JSON, and the refusal is the signatures', never "not JSON".
    #[test]
    fn below_the_threshold_nothing_is_parsed() {
        let (a, b, stranger) = (key(), key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public]);
        let bytes = b"this is not json at all".to_vec();
        let unknown_alg = format!("future-alg {}\n", "00".repeat(40)).into_bytes();
        for (sig, found) in [
            (signed_by(&[&a], &bytes), 1),
            (signed_by(&[&a, &a], &bytes), 1),
            (signed_by(&[&a, &stranger], &bytes), 1),
            (signed_by(&[&stranger], &bytes), 0),
            (
                [
                    signed_by(&[&b], &bytes),
                    unknown_alg.clone(),
                    unknown_alg.clone(),
                ]
                .concat(),
                1,
            ),
        ] {
            assert_eq!(
                verify(&bytes, &sig, &root),
                Err(KitRefusal::NotEnoughSignatures { found, needed: 2 })
            );
        }
        // Enough signatures over bytes that are not JSON: only now is it parsed — and refused.
        let sig = signed_by(&[&a, &b], &bytes);
        assert!(matches!(
            read_kit(&bytes, &sig, &root, "pilot"),
            Err(KitRefusal::NotJson(_))
        ));
    }

    /// Signatures over other bytes verify nothing; a malformed signature file is refused as
    /// such.
    #[test]
    fn the_signature_is_over_the_exact_bytes_and_its_file_must_be_well_formed() {
        let (a, b) = (key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public]);
        let bytes = serde_json::to_vec(&a_manifest(vec![])).unwrap();
        let mut other = bytes.clone();
        other.push(b' ');
        assert_eq!(
            verify(&other, &signed_by(&[&a, &b], &bytes), &root),
            Err(KitRefusal::NotEnoughSignatures {
                found: 0,
                needed: 2
            })
        );
        assert_eq!(
            verify(&bytes, b"", &root),
            Err(KitRefusal::Signature(SignatureFileRefusal::Empty))
        );
        assert_eq!(
            verify(&bytes, b"ed25519 00\n", &root),
            Err(KitRefusal::Signature(
                SignatureFileRefusal::MalformedEd25519(1)
            ))
        );
    }

    /// 256 KiB exactly is read; one byte more is refused before the signature file is even
    /// looked at.
    #[test]
    fn a_manifest_of_exactly_256_kib_is_read_one_byte_more_is_refused() {
        // The cap as a number, not as the constant asked about itself: 256 KiB (frozen, §15).
        assert_eq!(MAX_KIT_BYTES, 262_144);
        let (a, b) = (key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public]);
        let mut text = serde_json::to_string(&a_manifest(vec![an_entry()])).unwrap();
        // Pad with white space after the object (still one JSON document).
        text.push_str(&" ".repeat(MAX_KIT_BYTES - text.len()));
        let at_cap = text.into_bytes();
        assert_eq!(at_cap.len(), MAX_KIT_BYTES);
        let (kit, _) = read_kit(&at_cap, &signed_by(&[&a, &b], &at_cap), &root, "pilot").unwrap();
        assert_eq!(kit.kit.to_string(), "0.2.5");
        let mut over = at_cap.clone();
        over.push(b' ');
        assert_eq!(
            verify(&over, b"", &root),
            Err(KitRefusal::TooLarge(MAX_KIT_BYTES + 1))
        );
    }

    /// The channel must equal the configured one — after the signatures, never before.
    #[test]
    fn a_manifest_of_another_channel_is_refused() {
        let (a, b) = (key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public]);
        let bytes = serde_json::to_vec(&a_manifest(vec![])).unwrap();
        let sig = signed_by(&[&a, &b], &bytes);
        assert_eq!(
            read_kit(&bytes, &sig, &root, "production").unwrap_err(),
            KitRefusal::WrongChannel {
                kit: "pilot".into(),
                configured: "production".into()
            }
        );
        assert!(read_kit(&bytes, &sig, &root, "pilot").is_ok());
        assert_eq!(
            read_kit(&bytes, &signed_by(&[&a], &bytes), &root, "production").unwrap_err(),
            KitRefusal::NotEnoughSignatures {
                found: 1,
                needed: 2
            }
        );
    }

    // ─────────────────────────────────────── the header ───────────────────────────────────────

    #[test]
    fn a_well_formed_manifest_reads_every_header_field() {
        let kit = parse_value(&a_manifest(vec![an_entry()])).unwrap();
        assert_eq!(kit.kit_schema, 1);
        assert_eq!(kit.kit.to_string(), "0.2.5");
        assert_eq!(kit.channel, "pilot");
        assert_eq!(kit.serial, 41);
        assert_eq!(kit.issued_at, "2027-01-15T18:00:00Z");
        assert_eq!(kit.expires_at, None);
        assert_eq!(kit.updater.build, "0.2.4+1a2b3c4d");
        let v = &kit.updater.variants["x86_64-unknown-linux-gnu"];
        assert_eq!(
            v,
            &FileRef {
                path: "prro-updater".into(),
                size: 3000000,
                sha256: sha256_from_hex(HEX).unwrap(),
                url: None
            }
        );
        let Components::Read(entries) = kit.components else {
            panic!()
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].position, 1);
        assert_eq!(entries[0].id.as_deref(), Some("webcheck-mirror"));
        let d = entries[0].descriptor.as_ref().unwrap();
        assert_eq!(d.build, "0.2.5+5e6f7a8b");
        assert_eq!(d.kind, Kind::Unit);
        assert_eq!(d.gates, vec![]);
        assert_eq!(d.confirm, Confirm::Running);
        assert_eq!((d.beat_secs, d.confirm_secs, d.may_kill), (60, 120, false));
        assert_eq!(
            d.variants["i686-win7-windows-gnu"].url.as_deref(),
            Some("mirror-5e6f7a8b-i686.exe")
        );
    }

    /// Unknown header members — and the reserved top-level `settings` — are ignored, in the
    /// header and in `updater` and its variants.
    #[test]
    fn unknown_header_members_are_ignored() {
        let mut m = a_manifest(vec![an_entry()]);
        m["settings"] = json!({"anything": true});
        m["future"] = json!([1, 2]);
        m["updater"]["future"] = json!("x");
        m["updater"]["variants"]["x86_64-unknown-linux-gnu"]["signed_by"] = json!("x");
        let kit = parse_value(&m).unwrap();
        assert_eq!(kit, parse_value(&a_manifest(vec![an_entry()])).unwrap());
    }

    /// Every required header member, missing: refused, naming it.
    #[test]
    fn every_required_header_member_is_required() {
        for name in [
            "kit_schema",
            "kit",
            "channel",
            "serial",
            "issued_at",
            "updater",
            "components",
        ] {
            let mut m = a_manifest(vec![]);
            m.as_object_mut().unwrap().remove(name);
            assert_eq!(parse_value(&m), Err(KitRefusal::Missing(name)), "{name}");
        }
    }

    /// `serial` is a whole number from 1 to 2^53 − 1: 0, 2^53, a fraction, a negative number,
    /// text are refused; 1 and 2^53 − 1 are read.
    #[test]
    fn the_serial_is_a_whole_number_from_1_to_2_pow_53_minus_1() {
        for good in [json!(1), json!(SERIAL_MAX), json!(41)] {
            let mut m = a_manifest(vec![]);
            m["serial"] = good.clone();
            assert_eq!(parse_value(&m).unwrap().serial, good.as_u64().unwrap());
        }
        for bad in [
            json!(0),
            json!(SERIAL_MAX + 1),
            json!(1.5),
            json!(-1),
            json!("41"),
            json!(null),
        ] {
            let mut m = a_manifest(vec![]);
            m["serial"] = bad.clone();
            assert_eq!(
                parse_value(&m),
                Err(malformed(
                    "serial",
                    format!("is not a whole number from 1 to {SERIAL_MAX}")
                )),
                "{bad}"
            );
        }
        assert_eq!(SERIAL_MAX, 9_007_199_254_740_991);
    }

    #[test]
    fn kit_schema_is_a_whole_number_from_1() {
        for bad in [json!(0), json!("1"), json!(1.5), json!(-1)] {
            let mut m = a_manifest(vec![]);
            m["kit_schema"] = bad.clone();
            assert_eq!(
                parse_value(&m),
                Err(malformed("kit_schema", "is not a whole number from 1")),
                "{bad}"
            );
        }
    }

    /// A higher `kit_schema`: the header is read, the components are not — not even looked
    /// for, so a manifest without them (or with anything in them) is still a manifest.
    #[test]
    fn a_higher_kit_schema_reads_the_header_and_not_the_components() {
        let mut m = a_manifest(vec![json!("not an entry")]);
        m["kit_schema"] = json!(2);
        let kit = parse_value(&m).unwrap();
        assert_eq!(kit.components, Components::NewerSchema(2));
        assert_eq!(kit.serial, 41);
        m.as_object_mut().unwrap().remove("components");
        assert_eq!(
            parse_value(&m).unwrap().components,
            Components::NewerSchema(2)
        );
        // Schema 1 needs them.
        let mut one = a_manifest(vec![]);
        one.as_object_mut().unwrap().remove("components");
        assert_eq!(parse_value(&one), Err(KitRefusal::Missing("components")));
    }

    #[test]
    fn malformed_header_values_are_refused_naming_the_field() {
        let cases: Vec<(&str, Value, KitRefusal)> = vec![
            (
                "kit",
                json!("0.2"),
                malformed("kit", "\"0.2\" is not a MAJOR.MINOR.PATCH number"),
            ),
            ("kit", json!(25), malformed("kit", "is not text")),
            (
                "channel",
                json!("Pilot"),
                malformed("channel", "\"Pilot\" is not a token of a-z, 0-9 and -"),
            ),
            (
                "channel",
                json!(""),
                malformed("channel", "\"\" is not a token of a-z, 0-9 and -"),
            ),
            ("channel", json!(null), malformed("channel", "is not text")),
            (
                "issued_at",
                json!("yesterday"),
                malformed("issued_at", "\"yesterday\" is not an RFC 3339 time"),
            ),
            ("issued_at", json!(1), malformed("issued_at", "is not text")),
            (
                "expires_at",
                json!("2027-13-01T00:00:00Z"),
                malformed(
                    "expires_at",
                    "\"2027-13-01T00:00:00Z\" is not an RFC 3339 time",
                ),
            ),
            (
                "expires_at",
                json!(null),
                malformed("expires_at", "is not text"),
            ),
            (
                "updater",
                json!([]),
                malformed("updater", "is not an object"),
            ),
            (
                "components",
                json!({}),
                malformed("components", "is not a list"),
            ),
        ];
        for (field, value, want) in cases {
            let mut m = a_manifest(vec![]);
            m[field] = value.clone();
            assert_eq!(parse_value(&m), Err(want), "{field} = {value}");
        }
    }

    /// The `updater` header: build and variants are required and well formed; an unknown
    /// member of a variant is ignored (lenient), a malformed known one is not.
    #[test]
    fn the_updater_header_is_read_leniently_and_checked() {
        let cases: Vec<(Value, &str)> = vec![
            (json!({"variants": {}}), "has no build"),
            (json!({"build": 1, "variants": {}}), "build is not text"),
            (
                json!({"build": "0.2.4", "variants": {}}),
                "is not <number>+<fingerprint>",
            ),
            (json!({"build": "0.2.4+ab"}), "has no variants"),
            (
                json!({"build": "0.2.4+ab", "variants": []}),
                "variants is not an object",
            ),
            (
                json!({"build": "0.2.4+ab", "variants": {"X86": {}}}),
                "the variant key \"X86\" is not a token",
            ),
            (
                json!({"build": "0.2.4+ab", "variants": {"x": {"path": "/abs", "size": 1, "sha256": HEX}}}),
                "variant x: the path \"/abs\"",
            ),
            (
                json!({"build": "0.2.4+ab", "variants": {"x": {"path": "a", "size": 1, "sha256": HEX, "url": "a/b"}}}),
                "variant x: the url \"a/b\" is not a bare file name",
            ),
        ];
        for (updater, why) in cases {
            let mut m = a_manifest(vec![]);
            m["updater"] = updater.clone();
            match parse_value(&m) {
                Err(KitRefusal::Malformed {
                    field: "updater",
                    why: got,
                }) => {
                    assert!(got.contains(why), "{updater}: {got}")
                }
                other => panic!("{updater}: {other:?}"),
            }
        }
        let mut m = a_manifest(vec![]);
        m["updater"] = json!({"build": "0.2.4+ab", "variants": {}});
        assert_eq!(parse_value(&m).unwrap().updater.variants.len(), 0);
    }

    /// `expires_at` is read when present (and honoured: strictly after it is expired).
    #[test]
    fn expires_at_is_honoured_strictly_after_it() {
        let mut m = a_manifest(vec![]);
        m["expires_at"] = json!("2027-02-01T00:00:00+02:00");
        let kit = parse_value(&m).unwrap();
        let at: DateTime<Utc> = "2027-01-31T22:00:00Z".parse().unwrap();
        assert_eq!(kit.expires_at.map(|t| t.with_timezone(&Utc)), Some(at));
        assert!(!kit.expired(at - chrono::Duration::seconds(1)));
        assert!(!kit.expired(at));
        assert!(kit.expired(at + chrono::Duration::seconds(1)));
        let never = parse_value(&a_manifest(vec![])).unwrap();
        assert!(!never.expired(at + chrono::Duration::days(100_000)));
    }

    /// Not JSON, not an object, a member named twice at the top: refused as a whole.
    #[test]
    fn a_document_that_is_not_one_object_with_distinct_members_is_refused() {
        assert!(matches!(parse_kit(b"{"), Err(KitRefusal::NotJson(_))));
        assert_eq!(parse_kit(b"[]"), Err(KitRefusal::NotAnObject));
        let text = serde_json::to_string(&a_manifest(vec![])).unwrap();
        let twice = text.replacen("{", "{\"serial\":40,", 1);
        assert_eq!(
            parse_kit(twice.as_bytes()),
            Err(KitRefusal::DuplicateMember("serial".into()))
        );
        let in_updater = text.replacen("\"updater\":{", "\"updater\":{\"build\":\"0.1.0+aa\",", 1);
        assert_eq!(
            parse_kit(in_updater.as_bytes()),
            Err(malformed("updater", "names the member \"build\" twice"))
        );
    }

    // ─────────────────────────────────────── the entries ──────────────────────────────────────

    /// `gates` is required — `[]` is a statement; a missing `gates` refuses the entry, and so
    /// does `null` or anything else that is not a list.
    #[test]
    fn gates_is_required_and_empty_gates_is_a_statement() {
        assert_eq!(one(an_entry()).unwrap().gates, vec![]);
        assert_eq!(
            refused(edited(|e| {
                e.remove("gates");
            })),
            "gates is required: [] says no condition, deliberately"
        );
        for not_a_list in [json!(null), json!("idle"), json!({})] {
            assert_eq!(
                refused(edited(|e| {
                    e.insert("gates".into(), not_a_list.clone());
                })),
                "gates is not a list"
            );
        }
    }

    /// `confirm` is required, `running` or `ready`.
    #[test]
    fn confirm_is_required_with_no_default() {
        assert_eq!(
            refused(edited(|e| {
                e.remove("confirm");
            })),
            "confirm is required: running or ready, there is no default"
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("confirm".into(), json!("started"));
            })),
            "unknown confirm \"started\" (running or ready)"
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("confirm".into(), json!(true));
            })),
            "confirm is not text"
        );
    }

    /// `confirm: "ready"` needs `may_kill: true`; with it the entry is read; `running` needs
    /// nothing.
    #[test]
    fn ready_requires_may_kill() {
        let why = "confirm ready requires may_kill: true (a stop that is bounded)";
        assert_eq!(
            refused(edited(|e| {
                e.insert("confirm".into(), json!("ready"));
            })),
            why
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("confirm".into(), json!("ready"));
                e.insert("may_kill".into(), json!(false));
            })),
            why
        );
        let d = one(edited(|e| {
            e.insert("confirm".into(), json!("ready"));
            e.insert("may_kill".into(), json!(true));
        }))
        .unwrap();
        assert_eq!((d.confirm, d.may_kill), (Confirm::Ready, true));
        let d = one(edited(|e| {
            e.insert("may_kill".into(), json!(true));
        }))
        .unwrap();
        assert_eq!((d.confirm, d.may_kill), (Confirm::Running, true));
        assert_eq!(
            refused(edited(|e| {
                e.insert("may_kill".into(), json!("yes"));
            })),
            "may_kill is not true or false"
        );
    }

    /// The gate vocabulary: idle, quiet at two levels, held of 1 … 30 seconds.
    #[test]
    fn the_gate_vocabulary_is_read() {
        let d = one(edited(|e| {
            e.insert(
                "gates".into(),
                json!(["idle", {"quiet": "between_documents"}, {"quiet": "between_shifts"},
                       {"held": 1}, {"held": 30}]),
            );
        }))
        .unwrap();
        assert_eq!(
            d.gates,
            vec![
                Gate::Idle,
                Gate::Quiet(QuietLevel::BetweenDocuments),
                Gate::Quiet(QuietLevel::BetweenShifts),
                Gate::Held(1),
                Gate::Held(30),
            ]
        );
    }

    /// Every gate that is not in the vocabulary refuses its entry, with its reason.
    #[test]
    fn a_gate_outside_the_vocabulary_refuses_the_entry() {
        let held = format!("the held gate is a whole number of seconds from 1 to {MAX_HELD_SECS}");
        let cases: Vec<(Value, String)> = vec![
            (json!("host_closed"), HOST_CLOSED_RESERVED.into()),
            (json!({"host_closed": true}), HOST_CLOSED_RESERVED.into()),
            (json!("busy"), "unknown gate \"busy\"".into()),
            (json!({"busy": 1}), "unknown gate \"busy\"".into()),
            (
                json!({"quiet": "now"}),
                "the quiet gate's level is between_documents or between_shifts".into(),
            ),
            (
                json!({"quiet": 1}),
                "the quiet gate's level is between_documents or between_shifts".into(),
            ),
            (json!({"held": 0}), held.clone()),
            (json!({"held": 31}), held.clone()),
            (json!({"held": "5"}), held.clone()),
            (json!({}), "a gate object has exactly one member".into()),
            (
                json!({"quiet": "between_shifts", "held": 5}),
                "a gate object has exactly one member".into(),
            ),
            (
                json!(1),
                "a gate is a word or an object of one member".into(),
            ),
            (
                json!(null),
                "a gate is a word or an object of one member".into(),
            ),
            (
                json!(["idle"]),
                "a gate is a word or an object of one member".into(),
            ),
        ];
        for (gate, why) in cases {
            assert_eq!(
                refused(edited(|e| {
                    e.insert("gates".into(), json!(["idle", gate.clone()]));
                })),
                why,
                "{gate}"
            );
        }
    }

    /// The reserved words of appendix A refuse the entry: the kinds `session` and `files`, the
    /// layout `tree`, the gate `host_closed` (above); and `install`, `requires`.
    #[test]
    fn every_reserved_word_refuses_the_entry() {
        for kind in ["session", "files"] {
            assert_eq!(
                refused(edited(|e| {
                    e.insert("kind".into(), json!(kind));
                })),
                format!("the kind {kind} is reserved, not part of kit_schema 1")
            );
        }
        assert_eq!(
            refused(edited(|e| {
                e.insert("layout".into(), json!("tree"));
            })),
            "the layout tree is reserved, not part of kit_schema 1"
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("layout".into(), json!("file"));
            })),
            "layout is not a field of kit_schema 1 (a variant is one file)"
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("install".into(), json!({}));
            })),
            "install is reserved: putting a new program on a PC is not part of kit_schema 1"
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("requires".into(), json!([{"id": "x", "sha256": [HEX]}]));
            })),
            "requires is not supported by this build"
        );
    }

    /// An unknown field — anywhere in the entry — refuses it; the kind must be `unit`.
    #[test]
    fn an_unknown_field_or_kind_refuses_the_entry() {
        assert_eq!(
            refused(edited(|e| {
                e.insert("restricts".into(), json!(true));
            })),
            "unknown field \"restricts\""
        );
        assert_eq!(
            refused(edited(|e| {
                e["variants"]["i686-win7-windows-gnu"]["files"] = json!([]);
            })),
            "variant i686-win7-windows-gnu: unknown field \"files\""
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("kind".into(), json!("service"));
            })),
            "unknown kind \"service\""
        );
        assert_eq!(
            refused(edited(|e| {
                e.remove("kind");
            })),
            "kind is required"
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("kind".into(), json!(1));
            })),
            "kind is not text"
        );
        // Every field of kit_schema 1 is known.
        let d = one(edited(|e| {
            e.insert("beat_secs".into(), json!(10));
            e.insert("confirm_secs".into(), json!(60));
            e.insert("may_kill".into(), json!(true));
            e.insert("retire".into(), json!(false));
        }))
        .unwrap();
        assert_eq!((d.beat_secs, d.confirm_secs, d.may_kill), (10, 60, true));
    }

    /// `retire`: not supported by this build; with variants or build it is refused as such.
    #[test]
    fn retire_is_refused() {
        let retiring = |keep_variants: bool, keep_build: bool| {
            edited(|e| {
                e.insert("retire".into(), json!(true));
                if !keep_variants {
                    e.remove("variants");
                }
                if !keep_build {
                    e.remove("build");
                }
            })
        };
        let both = "an entry with retire carries neither variants nor build";
        assert_eq!(refused(retiring(true, true)), both);
        assert_eq!(refused(retiring(true, false)), both);
        assert_eq!(refused(retiring(false, true)), both);
        assert_eq!(
            refused(retiring(false, false)),
            "retire is not supported by this build"
        );
        assert_eq!(
            refused(edited(|e| {
                e.insert("retire".into(), json!("yes"));
            })),
            "retire is not true or false"
        );
    }

    /// The id, the build and the variants: required and well formed.
    #[test]
    fn the_id_build_and_variants_are_required_and_well_formed() {
        let cases: Vec<(Value, &str)> = vec![
            (
                edited(|e| {
                    e.remove("id");
                }),
                "id is required",
            ),
            (
                edited(|e| {
                    e.insert("id".into(), json!("Mirror"));
                }),
                "the id is not a token of a-z, 0-9 and -",
            ),
            (
                edited(|e| {
                    e.insert("id".into(), json!(7));
                }),
                "the id is not a token of a-z, 0-9 and -",
            ),
            (
                edited(|e| {
                    e.remove("build");
                }),
                "build is required",
            ),
            (
                edited(|e| {
                    e.insert("build".into(), json!(1));
                }),
                "build is not text",
            ),
            (
                edited(|e| {
                    e.insert("build".into(), json!("0.2.5"));
                }),
                "is not <number>+<fingerprint>",
            ),
            (
                edited(|e| {
                    e.remove("variants");
                }),
                "variants is required",
            ),
            (
                edited(|e| {
                    e.insert("variants".into(), json!([]));
                }),
                "variants is not an object",
            ),
            (
                edited(|e| {
                    e.insert("variants".into(), json!({"x y": {}}));
                }),
                "the variant key \"x y\" is not a token",
            ),
            (
                edited(|e| {
                    e.insert("variants".into(), json!({"x": []}));
                }),
                "variant x: the file is not an object",
            ),
            (
                edited(|e| {
                    e.insert("variants".into(), json!({"x": {"size": 1, "sha256": HEX}}));
                }),
                "variant x: path is required",
            ),
            (
                edited(|e| {
                    e.insert(
                        "variants".into(),
                        json!({"x": {"path": 1, "size": 1, "sha256": HEX}}),
                    );
                }),
                "variant x: path is not text",
            ),
            (
                edited(|e| {
                    e.insert(
                        "variants".into(),
                        json!({"x": {"path": "a/../b", "size": 1, "sha256": HEX}}),
                    );
                }),
                "variant x: the path \"a/../b\"",
            ),
            (
                edited(|e| {
                    e.insert(
                        "variants".into(),
                        json!({"x": {"path": "a", "sha256": HEX}}),
                    );
                }),
                "variant x: size is required",
            ),
            (
                edited(|e| {
                    e.insert(
                        "variants".into(),
                        json!({"x": {"path": "a", "size": -1, "sha256": HEX}}),
                    );
                }),
                "variant x: size is not a whole number",
            ),
            (
                edited(|e| {
                    e.insert("variants".into(), json!({"x": {"path": "a", "size": 1}}));
                }),
                "variant x: sha256 is required",
            ),
            (
                edited(|e| {
                    e.insert(
                        "variants".into(),
                        json!({"x": {"path": "a", "size": 1, "sha256": "ab"}}),
                    );
                }),
                "variant x: sha256 is not 64 hex digits",
            ),
            (
                edited(|e| {
                    e.insert(
                        "variants".into(),
                        json!({"x": {"path": "a", "size": 1, "sha256": 5}}),
                    );
                }),
                "variant x: sha256 is not 64 hex digits",
            ),
            (
                edited(|e| {
                    e.insert(
                        "variants".into(),
                        json!({"x": {"path": "a", "size": 1, "sha256": HEX, "url": 1}}),
                    );
                }),
                "variant x: url is not text",
            ),
            (
                edited(|e| {
                    e.insert("variants".into(), json!({"x": {"path": "a", "size": 1, "sha256": HEX, "url": "https://host/x"}}));
                }),
                "variant x: the url \"https://host/x\" is not a bare file name",
            ),
            (
                edited(|e| {
                    e.insert("beat_secs".into(), json!(0));
                }),
                "beat_secs is a whole number of seconds, at least 1",
            ),
            (
                edited(|e| {
                    e.insert("confirm_secs".into(), json!(0));
                }),
                "confirm_secs is a whole number of seconds, at least 1",
            ),
            (
                edited(|e| {
                    e.insert("confirm_secs".into(), json!("60"));
                }),
                "confirm_secs is a whole number of seconds, at least 1",
            ),
        ];
        for (entry, why) in cases {
            let got = refused(entry.clone());
            assert!(got.contains(why), "{entry}: {got}");
        }
        // The smallest periods are read.
        let d = one(edited(|e| {
            e.insert("beat_secs".into(), json!(1));
            e.insert("confirm_secs".into(), json!(1));
        }))
        .unwrap();
        assert_eq!((d.beat_secs, d.confirm_secs), (1, 1));
        // No url is no url (the default name is the SHA-256's hex, for the fetch).
        let d = one(edited(|e| {
            e["variants"]["i686-win7-windows-gnu"]
                .as_object_mut()
                .unwrap()
                .remove("url");
        }))
        .unwrap();
        assert_eq!(d.variants["i686-win7-windows-gnu"].url, None);
    }

    /// A member named twice in an entry, or in one of its variants, refuses that entry only.
    #[test]
    fn a_member_named_twice_refuses_the_entry_only() {
        let text = serde_json::to_string(&a_manifest(vec![an_entry(), {
            let mut e = an_entry();
            e["id"] = json!("other");
            e
        }]))
        .unwrap();
        let twice = text.replacen(
            "\"kind\":\"unit\"",
            "\"kind\":\"unit\",\"kind\":\"session\"",
            1,
        );
        let kit = parse_kit(twice.as_bytes()).unwrap();
        let Components::Read(entries) = kit.components else {
            panic!()
        };
        assert_eq!(
            entries[0].descriptor,
            Err("the member \"kind\" appears twice".into())
        );
        assert_eq!(entries[0].id.as_deref(), Some("webcheck-mirror"));
        assert!(entries[1].descriptor.is_ok());
        let in_file = text.replacen("\"size\":4194304", "\"size\":4194304,\"size\":1", 1);
        let kit = parse_kit(in_file.as_bytes()).unwrap();
        let Components::Read(entries) = kit.components else {
            panic!()
        };
        assert_eq!(
            entries[0].descriptor,
            Err("variant i686-win7-windows-gnu: the member \"size\" appears twice".into())
        );
        let in_variants = text.replacen(
            "\"variants\":{",
            "\"variants\":{\"i686-win7-windows-gnu\":{},",
            1,
        );
        let kit = parse_kit(in_variants.as_bytes()).unwrap();
        let Components::Read(entries) = kit.components else {
            panic!()
        };
        assert_eq!(
            entries[0].descriptor,
            Err("variants names \"i686-win7-windows-gnu\" twice".into())
        );
        // An id named twice gives the entry no id to be matched by.
        let id_twice = text.replacen("\"id\":\"other\"", "\"id\":\"other\",\"id\":\"third\"", 1);
        let kit = parse_kit(id_twice.as_bytes()).unwrap();
        let Components::Read(entries) = kit.components else {
            panic!()
        };
        assert_eq!(entries[1].id, None);
        assert_eq!(
            entries[1].descriptor,
            Err("the member \"id\" appears twice".into())
        );
    }

    /// A duplicate id refuses EVERY entry with it, whatever else they say; the others are read.
    #[test]
    fn a_duplicate_id_refuses_every_entry_with_it() {
        let mut broken_dup = an_entry();
        broken_dup["gates"] = json!(null);
        let mut other = an_entry();
        other["id"] = json!("tls-bridge");
        let kit =
            parse_value(&a_manifest(vec![an_entry(), other, an_entry(), broken_dup])).unwrap();
        let Components::Read(entries) = kit.components else {
            panic!()
        };
        let why = Err("the kit lists the id webcheck-mirror more than once".to_string());
        assert_eq!(entries[0].descriptor, why);
        assert!(entries[1].descriptor.is_ok());
        assert_eq!(entries[2].descriptor, why);
        assert_eq!(entries[3].descriptor, why);
        assert_eq!(
            entries.iter().map(|e| e.position).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
    }

    /// An entry that is not an object is refused and has no id; one entry's refusal never
    /// refuses the manifest.
    #[test]
    fn an_entry_that_is_not_an_object_is_refused_alone() {
        let kit = parse_value(&a_manifest(vec![
            json!("x"),
            an_entry(),
            json!({"id": "Bad"}),
        ]))
        .unwrap();
        let Components::Read(entries) = kit.components else {
            panic!()
        };
        assert_eq!(entries[0].id, None);
        assert_eq!(
            entries[0].descriptor,
            Err("the entry is not an object".into())
        );
        assert!(entries[1].descriptor.is_ok());
        assert_eq!(entries[2].id, None);
        assert_eq!(
            entries[2].descriptor,
            Err("the id is not a token of a-z, 0-9 and -".into())
        );
    }

    /// The two manifests are mutually unreadable (§3.1): a gateway release manifest (U1's
    /// `schema_version` format) is not a kit manifest — it has no `kit_schema`.
    #[test]
    fn a_gateway_release_manifest_is_not_a_kit_manifest() {
        let u1 = json!({
            "schema_version": 1, "version": "0.2.0", "urgency": "normal",
            "package_url": "prro-0.2.0.exe", "package_size": 1,
            "package_sha256": HEX, "issued_at": "2026-12-16T10:00:00Z",
            "notes": "", "target": "x86_64-pc-windows-gnu"
        });
        let (a, b) = (key(), key());
        let root = TrustRoot::rehearsal(vec![a.public, b.public]);
        let bytes = serde_json::to_vec_pretty(&u1).unwrap();
        assert_eq!(
            read_kit(&bytes, &signed_by(&[&a, &b], &bytes), &root, "pilot").unwrap_err(),
            KitRefusal::Missing("kit_schema")
        );
    }
}
