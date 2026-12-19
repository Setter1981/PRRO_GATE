//! The `prro-updater` program itself, run as a person runs it: its exit codes, what it prints
//! where, and its own file's hash against the kit's. Throwaway keys, a rehearsal root handed to
//! the child only (`PRRO_TEST_RELEASE_ROOT`), temporary folders — nothing real.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use prro_release_trust::{generate_key_pair, sha256_file, sign_manifest, to_hex};
use prro_updater::platform::OWN_TARGET;
use serde_json::json;

const PROGRAM: &str = env!("CARGO_BIN_EXE_prro-updater");

struct Pc {
    _dir: tempfile::TempDir,
    base: PathBuf,
    keys: Vec<(Vec<u8>, [u8; 32])>,
}

impl Pc {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(base.join("roots/tool")).unwrap();
        std::fs::write(base.join("roots/tool/tool.bin"), b"tool program").unwrap();
        std::fs::write(
            base.join("config.json"),
            json!({"config_schema": 1, "channel": "pilot"}).to_string(),
        )
        .unwrap();
        let keys = (0..2).map(|_| generate_key_pair().unwrap()).collect();
        Pc {
            _dir: dir,
            base,
            keys,
        }
    }

    fn root_value(&self) -> String {
        self.keys
            .iter()
            .map(|(_, public)| to_hex(public))
            .collect::<Vec<_>>()
            .join(",")
    }

    fn run(&self, words: &[&str]) -> Output {
        Command::new(PROGRAM)
            .arg("--state")
            .arg(self.base.join("state"))
            .arg("--config")
            .arg(self.base.join("config.json"))
            .args(words)
            .env("PRRO_TEST_RELEASE_ROOT", self.root_value())
            // Whatever a run reads of the platform's folders is this test's (Windows).
            .env("ProgramData", self.base.join("program-data"))
            .output()
            .unwrap()
    }

    /// A kit naming the tool (with `tool_sha256`) and the update service for this target
    /// (with `updater_sha256`), signed by the first `signers` keys.
    fn kit(&self, name: &str, tool_sha256: &str, updater_sha256: &str, signers: usize) -> PathBuf {
        let manifest = json!({
            "kit_schema": 1, "kit": "0.2.5", "channel": "pilot", "serial": 3,
            "issued_at": "2027-01-15T18:00:00Z",
            "updater": { "build": "0.2.4+1a2b3c4d", "variants": {
                OWN_TARGET: { "path": "prro-updater", "size": 1, "sha256": updater_sha256 } } },
            "components": [ { "id": "tool", "kind": "unit", "build": "0.2.5+5e6f7a8b",
                "gates": [], "confirm": "running",
                "variants": { OWN_TARGET: { "path": "tool.bin", "size": 12, "sha256": tool_sha256 } } } ]
        });
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let path = self.base.join(name);
        std::fs::write(&path, &bytes).unwrap();
        let sig: String = self.keys[..signers]
            .iter()
            .map(|(pkcs8, _)| sign_manifest(pkcs8, &bytes).unwrap())
            .collect();
        std::fs::write(self.base.join(format!("{name}.sig")), sig).unwrap();
        path
    }
}

fn hex_of_file(path: &Path) -> String {
    to_hex(&sha256_file(path).unwrap())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn version_names_the_number_and_the_target() {
    let out = Command::new(PROGRAM).arg("--version").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        format!(
            "prro-updater {} ({OWN_TARGET})\n",
            env!("CARGO_PKG_VERSION")
        )
    );
}

/// The Windows application manifest build.rs embeds (why it is there: build.rs).
const APP_MANIFEST: &str = include_str!("../app.manifest");

/// The `level` of every `requestedExecutionLevel` element in `bytes`: a manifest's text, or a
/// whole program file (an embedded manifest is plain UTF-8 XML in the resource section; LINK.EXE
/// may rewrite it with single quotes).
fn execution_levels(bytes: &[u8]) -> Vec<String> {
    const ELEMENT: &[u8] = b"requestedExecutionLevel";
    let mut levels = Vec::new();
    let mut at = 0;
    while let Some(found) = bytes[at..]
        .windows(ELEMENT.len())
        .position(|w| w == ELEMENT)
    {
        at += found + ELEMENT.len();
        let rest = &bytes[at..];
        let end = rest.iter().take(256).position(|&b| b == b'>');
        let tag = String::from_utf8_lossy(&rest[..end.unwrap_or(rest.len().min(256))]);
        if let Some(value) = tag.split(" level=").nth(1) {
            let mut chars = value.chars();
            if let Some(quote) = chars.next() {
                levels.push(chars.as_str().split(quote).next().unwrap_or("").to_owned());
            }
        }
    }
    levels
}

/// The manifest asks for no elevation (`asInvoker`, no UI access) and says nothing else: no
/// `supportedOS` list, code page, long paths or DPI setting — each would change how Windows treats
/// the program, and none was wanted.
#[test]
fn the_windows_manifest_asks_for_no_elevation_and_nothing_else() {
    assert_eq!(execution_levels(APP_MANIFEST.as_bytes()), ["asInvoker"]);
    assert!(
        APP_MANIFEST.contains(r#"uiAccess="false""#),
        "{APP_MANIFEST}"
    );
    for absent in [
        "compatibility",
        "windowsSettings",
        "dependency",
        "assemblyIdentity",
    ] {
        assert!(!APP_MANIFEST.contains(absent), "{absent} in {APP_MANIFEST}");
    }
}

/// The built Windows program carries that manifest. Without it Windows' installer detection
/// demands elevation for a 32-bit program named `…update…`, and an ordinary user's
/// `prro-updater.exe status` never runs.
#[cfg(windows)]
#[test]
fn the_windows_program_carries_the_manifest_as_invoker() {
    let program = std::fs::read(PROGRAM).unwrap();
    let mut levels = execution_levels(&program);
    levels.dedup();
    assert_eq!(levels, ["asInvoker"], "{PROGRAM}");
}

#[test]
fn a_usage_mistake_exits_2() {
    let out = Command::new(PROGRAM).arg("frobnicate").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("frobnicate"));
    assert!(out.stdout.is_empty());
}

/// `probe-mark` with a nonce that is not 32 lowercase hex digits: a usage error before
/// anything is written (on every platform; the probe folder is not even looked at — and on
/// Windows the program's `ProgramData` is this test's temporary folder all the same).
#[test]
fn probe_mark_refuses_a_nonce_that_could_name_another_file() {
    let pc = Pc::new();
    let program_data = pc.base.join("program-data");
    for nonce in ["..\\..\\x", "0123456789abcdef0123456789abc/de", "ABC"] {
        let out = Command::new(PROGRAM)
            .args(["probe-mark", "--nonce", nonce])
            .env("ProgramData", &program_data)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{nonce}");
        assert!(out.stdout.is_empty());
    }
    assert!(!program_data.exists(), "nothing written");
}

/// Off Windows the scheduler probe says it is not supported yet: every line, exit 1, and
/// nothing touched (it asks the scheduler before it makes any folder).
#[cfg(not(windows))]
#[test]
fn the_scheduler_probe_is_not_supported_off_windows_yet() {
    let out = Command::new(PROGRAM)
        .args(["probe", "scheduler"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let keys: Vec<&str> = stdout
        .lines()
        .map(|l| l.split('=').next().unwrap())
        .collect();
    assert_eq!(
        keys,
        [
            "probe",
            "platform",
            "job",
            "created",
            "run_now",
            "mark",
            "read_back.action",
            "read_back.account",
            "read_back.triggers",
            "read_back.enabled",
            "read_back.protection",
            "removed",
            "result"
        ],
        "{stdout}"
    );
    assert!(
        stdout.ends_with("result=NOT SUPPORTED on this platform yet\n"),
        "{stdout}"
    );
    assert_eq!(
        text(&out.stderr),
        "the scheduler probe is not supported on this platform yet\n"
    );
}

/// register → list → status (the program names itself by its own hash) → a refused kit →
/// forget: the exit codes, stdout for what it found, stderr for why it refused.
#[test]
fn register_status_and_forget_as_a_person_runs_them() {
    let pc = Pc::new();
    let root = pc.base.join("roots/tool").display().to_string();
    let out = pc.run(&[
        "register",
        "--id",
        "tool",
        "--kind",
        "unit",
        "--root",
        &root,
        "--unit-type",
        if cfg!(windows) {
            "windows-service"
        } else if cfg!(target_os = "macos") {
            "launchd"
        } else {
            "systemd"
        },
        "--unit-name",
        "tool.service",
        "--unit-label",
        "tool",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "registered: tool 1 (records/tool.1.json)\n"
    );
    let out = pc.run(&["list"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(text(&out.stdout).contains("record=tool.1.json component=tool instance=1"));

    let tool = hex_of_file(&pc.base.join("roots/tool/tool.bin"));
    let me = hex_of_file(Path::new(PROGRAM));
    let kit = pc.kit("kit.json", &tool, &me, 2);
    let out = pc.run(&["status", "--manifest", &kit.display().to_string()]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    assert!(
        lines[0].starts_with(
            "kit=0.2.5 serial=3 channel=pilot converged=true updater=0.2.4+1a2b3c4d \
             updater_wanted=0.2.4+1a2b3c4d signatures=2/2 floor=- replay=new"
        ),
        "{stdout}"
    );
    assert_eq!(
        lines[1],
        "component=tool instance=1 build=0.2.5+5e6f7a8b wanted=0.2.5+5e6f7a8b state=current"
    );
    assert!(out.stderr.is_empty());

    let other = pc.kit("other.json", &"00".repeat(32), &"00".repeat(32), 2);
    let out = pc.run(&["status", "--manifest", &other.display().to_string()]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(&format!("updater=sha256:{} ", &me[..16])),
        "{stdout}"
    );
    assert!(stdout.contains(" converged=false "), "{stdout}");
    assert!(stdout.contains("state=behind"), "{stdout}");

    let weak = pc.kit("weak.json", &tool, &me, 1);
    let out = pc.run(&["status", "--manifest", &weak.display().to_string()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        text(&out.stderr),
        format!(
            "refused: {}: not enough signatures: 1 distinct key(s) of the trust root verify, 2 needed\n",
            weak.display()
        )
    );

    let out = pc.run(&["forget", "--id", "tool"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        "forgotten: tool 1 (records/tool.1.json)\n"
    );
    let out = pc.run(&["forget", "--id", "tool"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "refused: forget tool 1: no record of tool 1\n"
    );
}
