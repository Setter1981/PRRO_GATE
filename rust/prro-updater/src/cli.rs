//! The command line (design §7.4): `prro-updater status | register | forget | list`, and
//! `prro-updater probe scheduler` (slice K3a).
//!
//! This build only LOOKS (slice K2, §19). `status`, run by hand, verifies a kit manifest given
//! as local files, reads the records, compares the installed files' SHA-256 with what the kit
//! lists and prints the rows; it writes nothing. What this build writes, exactly: the record
//! files in the state folder, by `register` and `forget` — run by an administrator (the state
//! folder's permissions decide who can). It replaces, stops and starts no program, installs
//! nothing and fetches nothing.
//!
//! `probe scheduler [--wait-seconds N]` (an administrator; [`crate::probe`] says what it proves,
//! what it cannot, and what it creates and removes) registers one job of the system's
//! scheduler, has it run, reads it back, and removes it and its files again; its job runs the
//! hidden `probe-mark --nonce <32 hex>`, which writes `<state>/probe/mark-<nonce>.json` and
//! nothing else. Neither takes `--state` or `--config`: the job runs as the system account and
//! finds the state folder by the platform's rule, so the probe uses that rule too.
//!
//! Exit codes: 0 done (for `probe`: PROVEN); 1 refused or failed, or not proven (one line on
//! stderr says why); 2 a usage error.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use prro_release_trust::{sha256_file, with_suffix, TrustRoot};
use sha2::{Digest, Sha256};

use crate::config::{load_config, Config};
use crate::kit::{read_kit, Kit, Verified};
use crate::plan::{field, plan, updater_shown, Platform};
use crate::platform::{Os, OWN_TARGET};
use crate::probe::{
    fresh_nonce, is_nonce, probe_scheduler, write_mark, Clock, Probe, RealClock, Verdict,
    DEFAULT_WAIT_SECONDS, PROBE_DIR, WAIT_SECONDS,
};
use crate::record::{forget, load_records, register, Guarded, Loaded, Record, Registered, Unit};
use crate::scheduler::{this_platform, Scheduler};
use crate::serial::{compare, compiled_floor, SerialVerdict, StoredFloor, COMPILED_FLOORS};

/// `prro-updater --version`: the program's own number and the target it was built for.
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("PRRO_UPDATER_TARGET"),
    ")"
);

/// A refusal or a failure: 1.
pub const EXIT_REFUSED: i32 = 1;
/// A usage error: 2.
pub const EXIT_USAGE: i32 = 2;

/// The folder, inside the state folder, of the last accepted manifest per channel (§4.4, §9.4).
/// This build reads it as the stored floor and never writes it.
pub const ACCEPTED_DIR: &str = "accepted";

#[derive(Parser, Debug)]
#[command(
    name = "prro-updater",
    version = VERSION,
    about = "The update service. This build only looks: it compares the installed programs with \
             a signed kit manifest and keeps the records of where they are installed; it replaces, \
             stops and starts no program. `probe scheduler` proves this PC's job scheduler and \
             removes what the proof created."
)]
struct Cli {
    /// The update service's state folder (default: the platform's).
    #[arg(long, global = true)]
    state: Option<PathBuf>,
    /// The configuration file (default: the platform's).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Verify a kit manifest and compare every recorded program with it. Changes nothing.
    Status {
        /// The kit manifest (`kit.json`), a local file.
        #[arg(long)]
        manifest: PathBuf,
        /// Its signature file (default: the manifest's path with `.sig` appended).
        #[arg(long)]
        sig: Option<PathBuf>,
    },
    /// Record where an installed copy of a component is (an administrator; installers call it).
    Register {
        #[arg(long)]
        id: String,
        #[arg(long, default_value = "1")]
        instance: String,
        /// What it was installed as: `unit`.
        #[arg(long)]
        kind: String,
        /// The component's own folder, an absolute path.
        #[arg(long)]
        root: PathBuf,
        /// Which of the kit's variants this copy is (default: this program's own target).
        #[arg(long)]
        variant: Option<String>,
        /// `windows-service`, `systemd` or `launchd`.
        #[arg(long)]
        unit_type: String,
        /// The unit's name (a Windows service, a systemd unit).
        #[arg(long)]
        unit_name: Option<String>,
        /// The unit's label (a launchd job).
        #[arg(long)]
        unit_label: Option<String>,
        /// Its heartbeat file, an absolute path.
        #[arg(long)]
        heartbeat: Option<PathBuf>,
        /// Installed and updated by something else: `package`, `image`, `store`, `self-update`.
        #[arg(long)]
        managed_by: Option<String>,
    },
    /// Remove the record of an installed copy (an administrator).
    Forget {
        #[arg(long)]
        id: String,
        #[arg(long, default_value = "1")]
        instance: String,
    },
    /// Print the records.
    List,
    /// Prove a part of this PC the update service will rely on (an administrator).
    Probe {
        #[command(subcommand)]
        what: ProbeWhat,
    },
    /// What the probe's job runs: writes `<state>/probe/mark-<nonce>.json` and exits.
    #[command(hide = true)]
    ProbeMark {
        /// 32 lowercase hex digits.
        #[arg(long, value_parser = nonce_arg)]
        nonce: String,
    },
}

#[derive(Subcommand, Debug)]
enum ProbeWhat {
    /// Register a job of the system's scheduler (the system account, at boot and every 15
    /// minutes) that runs this program; have it run now and see its mark; read it back (its
    /// action, account, triggers, who may change it); then delete it and remove its files.
    /// Changes nothing else. Prints one line per step and `result=PROVEN` or why not.
    Scheduler {
        /// How long to wait for the job's mark, in seconds (5 to 600).
        #[arg(long, default_value_t = DEFAULT_WAIT_SECONDS,
              value_parser = clap::value_parser!(u64).range(WAIT_SECONDS))]
        wait_seconds: u64,
    },
}

fn nonce_arg(value: &str) -> Result<String, String> {
    if is_nonce(value) {
        Ok(value.to_string())
    } else {
        Err("not 32 lowercase hex digits".into())
    }
}

/// Everything the commands take from outside the command line — so a test gives its own.
pub struct Env {
    /// The trust root kit manifests are checked against.
    pub root: TrustRoot,
    /// The platform's layout.
    pub os: Os,
    /// This program's own target: its variant, and a record's default one.
    pub own_target: String,
    /// This program's own file (its folder is guarded; its hash is compared with the kit's).
    pub own_exe: Option<PathBuf>,
    /// Now, for `expires_at` only.
    pub now: DateTime<Utc>,
    /// The compiled-in replay floors.
    pub compiled_floors: &'static [(&'static str, u64)],
    /// Reads an environment variable (the platform's default folders; the probe mark's
    /// account; Windows' `SystemRoot`).
    pub env_var: fn(&str) -> Option<OsString>,
    /// Makes the scheduler `probe scheduler` proves, for the probe's folder (where the Windows
    /// tools' temporary files go). There is no default: [`Env::real`] gives this platform's own
    /// ([`crate::scheduler::this_platform`]) and is the ONE place that reaches the system's
    /// scheduler; a test gives its own (a fake, or a refusal) — so no test can register a job
    /// of the system's scheduler without saying so.
    pub scheduler: SchedulerFor,
    /// The clock `probe scheduler` waits by.
    pub clock: Rc<dyn Clock>,
    /// A fresh nonce for `probe scheduler` (32 lowercase hex digits).
    pub nonce: fn() -> String,
}

/// See [`Env::scheduler`].
pub type SchedulerFor = Rc<dyn Fn(&Path) -> Rc<dyn Scheduler>>;

impl Env {
    /// The running program's.
    pub fn real() -> Env {
        Env {
            root: prro_release_trust::release_root(),
            os: Os::this(),
            own_target: OWN_TARGET.to_string(),
            own_exe: std::env::current_exe().ok(),
            now: Utc::now(),
            compiled_floors: COMPILED_FLOORS,
            env_var: |name| std::env::var_os(name),
            scheduler: Rc::new(|probe_dir: &Path| -> Rc<dyn Scheduler> {
                Rc::from(this_platform(
                    Os::this(),
                    &|name| std::env::var_os(name),
                    probe_dir,
                ))
            }),
            clock: Rc::new(RealClock::started()),
            nonce: fresh_nonce,
        }
    }
}

/// Why a command did not complete, and its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: i32,
    pub message: String,
}

fn refused(message: impl Into<String>) -> Failure {
    Failure {
        code: EXIT_REFUSED,
        message: message.into(),
    }
}

fn read(path: &Path) -> Result<Vec<u8>, Failure> {
    std::fs::read(path).map_err(|e| refused(format!("{}: {e}", path.display())))
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Run one command line (`args` with the program's name first). What it prints goes to `out`;
/// a failure says why.
pub fn run<I, T>(args: I, env: &Env, out: &mut Vec<String>) -> Result<(), Failure>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) if e.use_stderr() => {
            return Err(Failure {
                code: EXIT_USAGE,
                message: e.to_string().trim_end().to_string(),
            })
        }
        Err(e) => {
            // --help, --version
            out.extend(e.to_string().lines().map(str::to_string));
            return Ok(());
        }
    };
    let probing = matches!(cli.cmd, Cmd::Probe { .. } | Cmd::ProbeMark { .. });
    if probing && (cli.state.is_some() || cli.config.is_some()) {
        return Err(Failure {
            code: EXIT_USAGE,
            message: "probe and probe-mark take no --state or --config: the probe's job runs as \
                      the system account and finds the state folder by the platform's rule, so \
                      the probe uses that rule too"
                .into(),
        });
    }
    let state = cli.state.unwrap_or_else(|| env.os.state_dir(&env.env_var));
    if !state.is_absolute() {
        return Err(refused(format!(
            "the state folder {} is not an absolute path",
            state.display()
        )));
    }
    let config = cli
        .config
        .unwrap_or_else(|| env.os.config_file(&env.env_var));
    match cli.cmd {
        Cmd::Status { manifest, sig } => {
            let sig = sig.unwrap_or_else(|| with_suffix(&manifest, ".sig"));
            status(env, &state, &config, &manifest, &sig, out)
        }
        Cmd::Register {
            id,
            instance,
            kind,
            root,
            variant,
            unit_type,
            unit_name,
            unit_label,
            heartbeat,
            managed_by,
        } => {
            let record = Record {
                id,
                instance,
                kind,
                root,
                variant: Some(variant.unwrap_or_else(|| env.own_target.clone())),
                unit: Some(Unit {
                    unit_type,
                    name: unit_name,
                    label: unit_label,
                }),
                heartbeat,
                managed_by,
            };
            register_cmd(env, &state, &config, &record, out)
        }
        Cmd::Forget { id, instance } => match forget(&state, &id, &instance) {
            Ok(files) => {
                out.extend(
                    files
                        .iter()
                        .map(|f| format!("forgotten: {id} {instance} (records/{f})")),
                );
                Ok(())
            }
            Err(why) => Err(refused(format!("refused: forget {id} {instance}: {why}"))),
        },
        Cmd::List => list(env, &state, &config, out),
        Cmd::Probe {
            what: ProbeWhat::Scheduler { wait_seconds },
        } => probe_cmd(env, &state, Duration::from_secs(wait_seconds), out),
        Cmd::ProbeMark { nonce } => {
            let path = write_mark(&state.join(PROBE_DIR), &nonce, &env.env_var, env.now)
                .map_err(|why| refused(format!("refused: probe-mark: {why}")))?;
            out.push(format!("mark={}", path.display()));
            Ok(())
        }
    }
}

/// `probe scheduler`: the proof over the scheduler `env` gives, its lines printed; exit 0
/// only when PROVEN.
fn probe_cmd(
    env: &Env,
    state: &Path,
    wait: Duration,
    out: &mut Vec<String>,
) -> Result<(), Failure> {
    let probe_dir = state.join(PROBE_DIR);
    let scheduler = (env.scheduler)(&probe_dir);
    let nonce = (env.nonce)();
    let report = probe_scheduler(&Probe {
        scheduler: scheduler.as_ref(),
        clock: env.clock.as_ref(),
        probe_dir: &probe_dir,
        program: env.own_exe.clone(),
        nonce: &nonce,
        wait,
        platform: env.os.name(),
        target: &env.own_target,
    });
    out.extend(report.lines);
    match report.verdict {
        Verdict::Proven => Ok(()),
        Verdict::NotProven(first) => Err(refused(format!(
            "the scheduler is not proven on this PC: {first}"
        ))),
        Verdict::NotSupported => Err(refused(
            "the scheduler probe is not supported on this platform yet",
        )),
    }
}

/// The folders no record's root may overlap (§4.3): the state folder, this program's folder,
/// the configuration's protected folders.
fn guarded(env: &Env, state: &Path, config: &Config) -> Vec<Guarded> {
    let mut out = vec![Guarded {
        label: "the update service's state folder",
        path: state.to_path_buf(),
    }];
    if let Some(dir) = env.own_exe.as_deref().and_then(Path::parent) {
        out.push(Guarded {
            label: "the update service's program folder",
            path: dir.to_path_buf(),
        });
    }
    out.extend(config.protected.iter().map(|p| Guarded {
        label: "a protected folder",
        path: p.clone(),
    }));
    out
}

fn records(env: &Env, state: &Path, config: &Config) -> Result<Vec<Loaded>, Failure> {
    load_records(
        state,
        &guarded(env, state, config),
        env.os.case_insensitive_paths(),
    )
    .map_err(refused)
}

/// The stored floor (§9.4): `<state>/accepted/<channel>/kit.json` and its `.sig`, verified
/// again with this build's root and channel. None there: no floor. There but not verifying:
/// not a floor — and why, to report.
fn stored_floor(env: &Env, state: &Path, channel: &str) -> (Option<StoredFloor>, Option<String>) {
    let manifest = state.join(ACCEPTED_DIR).join(channel).join("kit.json");
    let bytes = match std::fs::read(&manifest) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, None),
        Err(e) => return (None, Some(format!("{}: {e}", manifest.display()))),
    };
    let sig_path = with_suffix(&manifest, ".sig");
    let sig = match std::fs::read(&sig_path) {
        Ok(sig) => sig,
        Err(e) => return (None, Some(format!("{}: {e}", sig_path.display()))),
    };
    match read_kit(&bytes, &sig, &env.root, channel) {
        Ok((kit, _)) => (
            Some(StoredFloor {
                serial: kit.serial,
                sha256: sha256(&bytes),
            }),
            None,
        ),
        Err(e) => (None, Some(format!("{}: {e}", manifest.display()))),
    }
}

fn status(
    env: &Env,
    state: &Path,
    config_path: &Path,
    manifest: &Path,
    sig: &Path,
    out: &mut Vec<String>,
) -> Result<(), Failure> {
    let config = load_config(config_path).map_err(refused)?;
    let bytes = read(manifest)?;
    let sig_bytes = read(sig)?;
    let (kit, verified) = read_kit(&bytes, &sig_bytes, &env.root, &config.channel)
        .map_err(|e| refused(format!("refused: {}: {e}", manifest.display())))?;
    let (stored, stored_problem) = stored_floor(env, state, &config.channel);
    let compiled = compiled_floor(env.compiled_floors, &config.channel);
    let floor = match (stored.map(|s| s.serial), compiled) {
        (Some(s), Some(c)) => Some(s.max(c)),
        (s, c) => s.or(c),
    };
    let replay = match compare(kit.serial, sha256(&bytes), stored, compiled) {
        SerialVerdict::New => "new",
        SerialVerdict::Same => "same",
        SerialVerdict::Older { floor } => {
            return Err(refused(format!(
                "refused: {}: older than accepted (serial {} is below {floor})",
                manifest.display(),
                kit.serial
            )))
        }
        SerialVerdict::Conflict => {
            return Err(refused(format!(
                "refused: {}: another manifest was accepted under serial {}; two manifests \
                 under one serial are never a release",
                manifest.display(),
                kit.serial
            )))
        }
    };
    let platform = Platform {
        unit_types: env.os.unit_types(),
        own_target: env.own_target.clone(),
    };
    let loaded = records(env, state, &config)?;
    let the_plan = plan(&kit.components, &loaded, &platform, &mut |path| {
        sha256_file(path).map_err(|e| e.to_string())
    });
    let own_hash = env.own_exe.as_deref().and_then(|p| sha256_file(p).ok());
    out.push(header(
        env,
        &kit,
        &verified,
        the_plan.converged,
        own_hash,
        floor,
        replay,
    ));
    if let Some(why) = stored_problem {
        out.push(format!("stored_floor=refused {}", field("reason", &why)));
    }
    out.extend(the_plan.rows.iter().map(|row| row.line()));
    Ok(())
}

/// The kit line (§7.4, §8): the kit's number beside this program's own build, and what the
/// manifest's checks found.
fn header(
    env: &Env,
    kit: &Kit,
    verified: &Verified,
    converged: bool,
    own_hash: Option<[u8; 32]>,
    floor: Option<u64>,
    replay: &str,
) -> String {
    let (updater, updater_wanted) = updater_shown(&kit.updater, &env.own_target, own_hash);
    let mut line = [
        field("kit", &kit.kit.to_string()),
        field("serial", &kit.serial.to_string()),
        field("channel", &kit.channel),
        field("converged", if converged { "true" } else { "false" }),
        field("updater", &updater),
        field("updater_wanted", &updater_wanted),
        field(
            "signatures",
            &format!("{}/{}", verified.distinct_keys(), verified.threshold()),
        ),
        field("floor", &floor.map_or("-".to_string(), |f| f.to_string())),
        field("replay", replay),
        field("issued_at", &kit.issued_at),
    ]
    .join(" ");
    if let Some(expires_at) = kit.expires_at {
        line.push(' ');
        line.push_str(&field("expires_at", &expires_at.to_rfc3339()));
        line.push(' ');
        line.push_str(&field(
            "expired",
            if kit.expired(env.now) {
                "yes: nothing new is installed from this kit"
            } else {
                "no"
            },
        ));
    }
    line
}

fn register_cmd(
    env: &Env,
    state: &Path,
    config_path: &Path,
    record: &Record,
    out: &mut Vec<String>,
) -> Result<(), Failure> {
    let config = load_config(config_path).map_err(refused)?;
    let done = register(
        state,
        record,
        &guarded(env, state, &config),
        env.os.unit_types(),
        env.os.case_insensitive_paths(),
    )
    .map_err(|why| {
        refused(format!(
            "refused: register {} {}: {why}; nothing was written",
            record.id, record.instance
        ))
    })?;
    out.push(match done {
        Registered::New(file) => format!(
            "registered: {} {} (records/{file})",
            record.id, record.instance
        ),
        Registered::Replaced(file) => format!(
            "registered: {} {} (records/{file}, replacing the record that was there)",
            record.id, record.instance
        ),
    });
    Ok(())
}

fn list(env: &Env, state: &Path, config_path: &Path, out: &mut Vec<String>) -> Result<(), Failure> {
    let config = load_config(config_path).map_err(refused)?;
    let loaded = records(env, state, &config)?;
    out.push(format!(
        "{} {}",
        field("state", &state.display().to_string()),
        field("records", &loaded.len().to_string())
    ));
    out.extend(loaded.iter().map(list_line));
    Ok(())
}

/// One record as `list` prints it.
fn list_line(loaded: &Loaded) -> String {
    let file = field("record", &loaded.file);
    let r = match &loaded.record {
        Ok(r) => r,
        Err(why) => return format!("{file} state=refused {}", field("reason", why)),
    };
    let shown = |p: &Option<PathBuf>| {
        p.as_ref()
            .map_or("-".to_string(), |p| p.display().to_string())
    };
    let mut line = [
        file,
        field("component", &r.id),
        field("instance", &r.instance),
        field("kind", &r.kind),
        field("root", &r.root.display().to_string()),
        field("variant", r.variant.as_deref().unwrap_or("-")),
        field(
            "unit",
            &r.unit.as_ref().map_or("-".to_string(), Unit::shown),
        ),
        field("heartbeat", &shown(&r.heartbeat)),
        field("managed_by", r.managed_by.as_deref().unwrap_or("-")),
    ]
    .join(" ");
    if let Some(why) = &loaded.conflict {
        line.push_str(" state=refused ");
        line.push_str(&field("reason", why));
    }
    line
}

#[cfg(test)]
mod tests {
    //! The commands as the command line drives them, on a pretend PC in temporary folders,
    //! with throwaway keys and a rehearsal trust root — nothing real.

    use super::*;
    use crate::kit::tests::{a_manifest, an_entry, key, signed_by, Key};
    use crate::probe::{mark_file, FakeClock};
    use crate::record::tests::real_dir;
    use crate::record::RECORDS_DIR;
    use crate::scheduler::fake::{Call, FakeScheduler};
    use crate::scheduler::JobSpec;
    use prro_release_trust::to_hex;
    use serde_json::{json, Value};
    use std::cell::RefCell;

    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const PROBE_NONCE: &str = "89abcdef0123456789abcdef01234567";
    const PROBE_JOB: &str = "PrroUpdaterProbe-89abcdef";
    const MIRROR_BYTES: &[u8] = b"the mirror program";
    const EXE_BYTES: &[u8] = b"the update service program";

    struct Site {
        _dirs: Vec<tempfile::TempDir>,
        state: PathBuf,
        config: PathBuf,
        roots: PathBuf,
        files: PathBuf,
        exe: PathBuf,
        keys: [Key; 3],
        floors: &'static [(&'static str, u64)],
        now: DateTime<Utc>,
    }

    fn hex_of(bytes: &[u8]) -> String {
        to_hex(&sha256(bytes))
    }

    impl Site {
        fn new() -> Self {
            let (t1, state) = real_dir();
            let (t2, roots) = real_dir();
            let (t3, files) = real_dir();
            let (t4, program) = real_dir();
            // The site's own `ProgramData`: a test that switches to the Windows layout lands
            // here, never in the PC's own.
            let (t5, program_data) = real_dir();
            VARS.with(|vars| *vars.borrow_mut() = vec![("ProgramData", program_data.into())]);
            let exe = program.join("prro-updater");
            std::fs::write(&exe, EXE_BYTES).unwrap();
            let config = files.join("config.json");
            std::fs::write(
                &config,
                json!({"config_schema": 1, "channel": "pilot",
                       "protected": [roots.join("gateway").display().to_string()]})
                .to_string(),
            )
            .unwrap();
            std::fs::create_dir_all(roots.join("mirror")).unwrap();
            std::fs::write(
                roots.join("mirror").join("prro-webcheck-mirror.exe"),
                MIRROR_BYTES,
            )
            .unwrap();
            Site {
                _dirs: vec![t1, t2, t3, t4, t5],
                state,
                config,
                roots,
                files,
                exe,
                keys: [key(), key(), key()],
                floors: &[],
                now: "2027-02-01T00:00:00Z".parse().unwrap(),
            }
        }

        fn env(&self) -> Env {
            Env {
                root: TrustRoot::rehearsal(self.keys.iter().map(|k| k.public).collect()),
                os: Os::Linux,
                own_target: LINUX.into(),
                own_exe: Some(self.exe.clone()),
                now: self.now,
                compiled_floors: self.floors,
                env_var: test_var,
                // No scheduler unless the test gives one: `probe scheduler` without it fails
                // the test loudly instead of reaching the system's scheduler.
                scheduler: Rc::new(|_: &Path| -> Rc<dyn Scheduler> { Rc::new(NoneGiven) }),
                clock: Rc::new(FakeClock::default()),
                nonce: || PROBE_NONCE.to_string(),
            }
        }

        fn run(&self, words: &[&str]) -> (Result<(), Failure>, Vec<String>) {
            let state = self.state.display().to_string();
            let config = self.config.display().to_string();
            let mut args = vec!["prro-updater", "--state", &state, "--config", &config];
            args.extend_from_slice(words);
            let mut out = Vec::new();
            let result = run(args, &self.env(), &mut out);
            (result, out)
        }

        /// A kit manifest of `entries` (edited by `edit`), signed by `signers`, written as
        /// `<name>` and `<name>.sig`.
        fn kit(
            &self,
            name: &str,
            entries: Vec<Value>,
            signers: &[usize],
            edit: impl FnOnce(&mut Value),
        ) -> PathBuf {
            let mut m = a_manifest(entries);
            edit(&mut m);
            let bytes = serde_json::to_vec_pretty(&m).unwrap();
            let path = self.files.join(name);
            std::fs::write(&path, &bytes).unwrap();
            let keys: Vec<&Key> = signers.iter().map(|i| &self.keys[*i]).collect();
            std::fs::write(with_suffix(&path, ".sig"), signed_by(&keys, &bytes)).unwrap();
            path
        }

        /// The mirror's entry, listing the file the site has.
        fn mirror(&self) -> Value {
            let mut e = an_entry();
            e["variants"] = json!({ LINUX: {
                "path": "prro-webcheck-mirror.exe", "size": MIRROR_BYTES.len(),
                "sha256": hex_of(MIRROR_BYTES) } });
            e
        }

        fn register_mirror(&self) {
            let root = self.roots.join("mirror").display().to_string();
            let (result, _) = self.run(&[
                "register",
                "--id",
                "webcheck-mirror",
                "--kind",
                "unit",
                "--root",
                &root,
                "--unit-type",
                "systemd",
                "--unit-name",
                "mirror.service",
            ]);
            result.unwrap();
        }

        fn status(&self, manifest: &Path) -> (Result<(), Failure>, Vec<String>) {
            self.run(&["status", "--manifest", &manifest.display().to_string()])
        }

        /// Every file under the state folder, with its bytes.
        fn state_files(&self) -> Vec<(PathBuf, Vec<u8>)> {
            fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    return;
                };
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, out);
                    } else {
                        out.push((p.clone(), std::fs::read(&p).unwrap()));
                    }
                }
            }
            let mut out = Vec::new();
            walk(&self.state, &mut out);
            out.sort();
            out
        }
    }

    const HEADER_TAIL: &str =
        "updater_wanted=0.2.4+1a2b3c4d signatures=2/2 floor=- replay=new issued_at=2027-01-15T18:00:00Z";

    /// `status`: the kit line, then one row per component — and nothing is written.
    #[test]
    fn status_prints_the_kit_line_and_the_rows_and_writes_nothing() {
        let site = Site::new();
        site.register_mirror();
        let manifest = site.kit("kit.json", vec![site.mirror()], &[0, 1], |_| {});
        let before = site.state_files();
        let (result, out) = site.status(&manifest);
        result.unwrap();
        assert_eq!(
            out,
            vec![
                format!(
                    "kit=0.2.5 serial=41 channel=pilot converged=true updater=sha256:{} {HEADER_TAIL}",
                    &hex_of(EXE_BYTES)[..16]
                ),
                "component=webcheck-mirror instance=1 build=0.2.5+5e6f7a8b wanted=0.2.5+5e6f7a8b state=current".to_string(),
            ]
        );
        assert_eq!(site.state_files(), before, "status writes nothing");
        // The installed file changed: behind, not converged; still nothing written.
        std::fs::write(
            site.roots.join("mirror").join("prro-webcheck-mirror.exe"),
            b"other",
        )
        .unwrap();
        let (result, out) = site.status(&manifest);
        result.unwrap();
        assert!(out[0].contains(" converged=false "), "{}", out[0]);
        assert_eq!(
            out[1],
            format!(
                "component=webcheck-mirror instance=1 build=sha256:{} wanted=0.2.5+5e6f7a8b state=behind",
                &hex_of(b"other")[..16]
            )
        );
        assert_eq!(site.state_files(), before);
    }

    /// The update service names itself by its own file's hash: the kit's build when the kit
    /// lists that hash for its target.
    #[test]
    fn status_names_the_update_service_by_its_own_hash() {
        let site = Site::new();
        let manifest = site.kit("kit.json", vec![], &[1, 2], |m| {
            m["updater"]["variants"][LINUX]["sha256"] = json!(hex_of(EXE_BYTES));
        });
        let (result, out) = site.status(&manifest);
        result.unwrap();
        assert_eq!(
            out,
            vec![format!("kit=0.2.5 serial=41 channel=pilot converged=true updater=0.2.4+1a2b3c4d {HEADER_TAIL}")]
        );
    }

    /// A kit without enough signatures, of another channel, or not there: refused (exit 1),
    /// nothing printed.
    #[test]
    fn status_refuses_a_kit_that_does_not_verify() {
        let site = Site::new();
        let one = site.kit("one.json", vec![site.mirror()], &[0], |_| {});
        let (result, out) = site.status(&one);
        assert_eq!(
            result,
            Err(Failure {
                code: EXIT_REFUSED,
                message: format!(
                    "refused: {}: not enough signatures: 1 distinct key(s) of the trust root verify, 2 needed",
                    one.display()
                )
            })
        );
        assert!(out.is_empty());
        let other = site.kit("other.json", vec![], &[0, 2], |m| {
            m["channel"] = json!("production")
        });
        let (result, _) = site.status(&other);
        assert!(result.unwrap_err().message.ends_with(
            "the kit manifest is for the channel \"production\"; this PC follows \"pilot\""
        ));
        let (result, _) = site.status(&site.files.join("absent.json"));
        assert_eq!(result.unwrap_err().code, EXIT_REFUSED);
        // --sig names the signature file; the default is the manifest's path with `.sig`.
        let two = site.kit("two.json", vec![], &[0, 1], |_| {});
        let (result, _) = site.run(&[
            "status",
            "--manifest",
            &two.display().to_string(),
            "--sig",
            &with_suffix(&one, ".sig").display().to_string(),
        ]);
        assert!(result
            .unwrap_err()
            .message
            .contains("not enough signatures"));
    }

    fn accept(site: &Site, manifest: &Path) {
        let dir = site.state.join(ACCEPTED_DIR).join("pilot");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(manifest, dir.join("kit.json")).unwrap();
        std::fs::copy(with_suffix(manifest, ".sig"), dir.join("kit.json.sig")).unwrap();
    }

    /// The stored floor (§9.4): the same manifest is `same`; an older serial, or another
    /// manifest under the stored serial, is refused; a higher one is new.
    #[test]
    fn status_compares_the_serial_with_the_stored_floor() {
        let site = Site::new();
        let accepted = site.kit("accepted.json", vec![], &[0, 1], |_| {});
        accept(&site, &accepted);
        let (result, out) = site.status(&accepted);
        result.unwrap();
        assert!(out[0].contains(" floor=41 replay=same "), "{}", out[0]);
        let older = site.kit("older.json", vec![], &[0, 1], |m| m["serial"] = json!(40));
        let (result, _) = site.status(&older);
        assert_eq!(
            result.unwrap_err().message,
            format!(
                "refused: {}: older than accepted (serial 40 is below 41)",
                older.display()
            )
        );
        let twin = site.kit("twin.json", vec![], &[0, 1], |m| m["kit"] = json!("0.2.6"));
        let (result, _) = site.status(&twin);
        assert!(result
            .unwrap_err()
            .message
            .ends_with("another manifest was accepted under serial 41; two manifests under one serial are never a release"));
        let newer = site.kit("newer.json", vec![], &[0, 1], |m| m["serial"] = json!(42));
        let (result, out) = site.status(&newer);
        result.unwrap();
        assert!(out[0].contains(" floor=41 replay=new "), "{}", out[0]);
    }

    /// A stored manifest that does not verify is not a floor: it is reported, and anything is
    /// new again (no compiled-in floor here).
    #[test]
    fn a_stored_manifest_that_does_not_verify_is_not_a_floor() {
        let site = Site::new();
        let weak = site.kit("weak.json", vec![], &[2], |m| m["serial"] = json!(90));
        accept(&site, &weak);
        let manifest = site.kit("kit.json", vec![], &[0, 1], |_| {});
        let (result, out) = site.status(&manifest);
        result.unwrap();
        assert!(out[0].contains(" floor=- replay=new "), "{}", out[0]);
        let stored = site.state.join(ACCEPTED_DIR).join("pilot").join("kit.json");
        assert_eq!(
            out[1],
            format!(
                "stored_floor=refused reason={:?}",
                format!(
                    "{}: not enough signatures: 1 distinct key(s) of the trust root verify, 2 needed",
                    stored.display()
                )
            )
        );
        std::fs::remove_file(with_suffix(&stored, ".sig")).unwrap();
        let (_, out) = site.status(&manifest);
        assert!(
            out[1].starts_with("stored_floor=refused reason="),
            "{out:?}"
        );
        // A stored manifest that is there but cannot be read is reported too (only an absent
        // one is no floor in silence).
        std::fs::remove_file(&stored).unwrap();
        std::fs::create_dir(&stored).unwrap();
        let (result, out) = site.status(&manifest);
        result.unwrap();
        assert_eq!(out.len(), 2, "{out:?}");
        // The reason is printed quoted and escaped (a Windows path has backslashes): the
        // expected beginning is escaped the same way, without its closing quote.
        let quoted = format!("{:?}", format!("{}: ", stored.display()));
        assert!(
            out[1].starts_with(&format!(
                "stored_floor=refused reason={}",
                &quoted[..quoted.len() - 1]
            )),
            "{out:?}"
        );
    }

    /// The compiled-in floor: below it refused, at it taken; the higher floor is shown.
    #[test]
    fn status_compares_the_serial_with_the_compiled_in_floor() {
        let mut site = Site::new();
        site.floors = &[("production", 99), ("pilot", 50)];
        let manifest = site.kit("kit.json", vec![], &[0, 1], |_| {});
        let (result, _) = site.status(&manifest);
        assert!(result
            .unwrap_err()
            .message
            .ends_with("older than accepted (serial 41 is below 50)"));
        let at = site.kit("at.json", vec![], &[0, 1], |m| m["serial"] = json!(50));
        let (result, out) = site.status(&at);
        result.unwrap();
        assert!(out[0].contains(" floor=50 replay=new "), "{}", out[0]);
        // With a stored floor too, the higher one is shown.
        let stored = site.kit("stored.json", vec![], &[0, 1], |m| m["serial"] = json!(60));
        accept(&site, &stored);
        let (_, out) = site.status(&stored);
        assert!(out[0].contains(" floor=60 replay=same "), "{}", out[0]);
    }

    /// `expires_at` is honoured: past it, the kit line says nothing new is installed from it.
    #[test]
    fn status_says_when_the_kit_has_expired() {
        let site = Site::new();
        let past = site.kit("past.json", vec![], &[0, 1], |m| {
            m["expires_at"] = json!("2027-01-31T23:59:59Z")
        });
        let (result, out) = site.status(&past);
        result.unwrap();
        assert!(
            out[0].ends_with(
                " expires_at=2027-01-31T23:59:59+00:00 expired=\"yes: nothing new is installed from this kit\""
            ),
            "{}",
            out[0]
        );
        let future = site.kit("future.json", vec![], &[0, 1], |m| {
            m["expires_at"] = json!("2027-02-01T00:00:01Z")
        });
        let (_, out) = site.status(&future);
        assert!(
            out[0].ends_with(" expires_at=2027-02-01T00:00:01+00:00 expired=no"),
            "{}",
            out[0]
        );
        let (_, out) = site.status(&site.kit("none.json", vec![], &[0, 1], |_| {}));
        assert!(!out[0].contains("expire"), "{}", out[0]);
    }

    /// register, list, forget — through the command line.
    #[test]
    fn register_list_and_forget() {
        let site = Site::new();
        let state_field = field("state", &site.state.display().to_string());
        let (result, out) = site.run(&["list"]);
        result.unwrap();
        assert_eq!(out, vec![format!("{state_field} records=0")]);
        site.register_mirror();
        let root = site.roots.join("mirror").display().to_string();
        let (result, out) = site.run(&[
            "register",
            "--id",
            "webcheck-mirror",
            "--kind",
            "unit",
            "--root",
            &root,
            "--unit-type",
            "systemd",
            "--unit-name",
            "mirror.service",
            "--heartbeat",
            &site.roots.join("beat.json").display().to_string(),
            "--variant",
            "i686-win7-windows-gnu",
        ]);
        result.unwrap();
        assert_eq!(
            out,
            vec!["registered: webcheck-mirror 1 (records/webcheck-mirror.1.json, replacing the record that was there)".to_string()]
        );
        let (result, out) = site.run(&["list"]);
        result.unwrap();
        assert_eq!(
            out,
            vec![
                format!("{state_field} records=1"),
                format!(
                    "record=webcheck-mirror.1.json component=webcheck-mirror instance=1 kind=unit {} variant=i686-win7-windows-gnu unit=systemd:mirror.service {} managed_by=-",
                    field("root", &root),
                    field("heartbeat", &site.roots.join("beat.json").display().to_string())
                ),
            ]
        );
        let (result, out) = site.run(&["forget", "--id", "webcheck-mirror"]);
        result.unwrap();
        assert_eq!(
            out,
            vec!["forgotten: webcheck-mirror 1 (records/webcheck-mirror.1.json)".to_string()]
        );
        let (result, _) = site.run(&["forget", "--id", "webcheck-mirror", "--instance", "1"]);
        assert_eq!(
            result,
            Err(Failure {
                code: EXIT_REFUSED,
                message: "refused: forget webcheck-mirror 1: no record of webcheck-mirror 1".into()
            })
        );
    }

    /// A record without --variant gets this program's own target; a managed one says by what.
    #[test]
    fn register_writes_the_own_target_as_the_default_variant() {
        let site = Site::new();
        site.register_mirror();
        let bytes =
            std::fs::read(site.state.join(RECORDS_DIR).join("webcheck-mirror.1.json")).unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["variant"], json!(LINUX));
        assert_eq!(v["record_schema"], json!(1));
    }

    /// A root on top of the state folder, this program's folder or a protected folder is
    /// refused, and nothing is written.
    #[test]
    fn register_refuses_a_root_over_a_guarded_folder() {
        let site = Site::new();
        std::fs::create_dir_all(site.roots.join("gateway").join("data")).unwrap();
        std::fs::create_dir_all(&site.state).unwrap();
        let program = site.exe.parent().unwrap().to_path_buf();
        for (root, label) in [
            (
                site.roots.join("gateway").join("data"),
                "a protected folder",
            ),
            (site.state.clone(), "the update service's state folder"),
            (program.clone(), "the update service's program folder"),
        ] {
            let (result, _) = site.run(&[
                "register",
                "--id",
                "x",
                "--kind",
                "unit",
                "--root",
                &root.display().to_string(),
                "--unit-type",
                "systemd",
                "--unit-name",
                "x.service",
            ]);
            let message = result.unwrap_err().message;
            assert!(
                message.starts_with("refused: register x 1: its root overlaps "),
                "{message}"
            );
            assert!(message.contains(label), "{message}");
            assert!(message.ends_with("; nothing was written"), "{message}");
        }
        assert!(!site.state.join(RECORDS_DIR).exists());
        // The protected folders come from the configuration: without it, register refuses.
        std::fs::remove_file(&site.config).unwrap();
        let root = site.roots.join("mirror").display().to_string();
        let (result, _) = site.run(&[
            "register",
            "--id",
            "m",
            "--kind",
            "unit",
            "--root",
            &root,
            "--unit-type",
            "systemd",
            "--unit-name",
            "m.service",
        ]);
        assert!(result
            .unwrap_err()
            .message
            .starts_with("the configuration "));
    }

    /// `list` shows a record that cannot be read and one the set rules refuse; `status` shows
    /// them refused too, and they keep the site from being converged.
    #[test]
    fn list_and_status_show_refused_records() {
        let site = Site::new();
        site.register_mirror();
        let dir = site.state.join(RECORDS_DIR);
        std::fs::write(dir.join("broken.json"), b"{").unwrap();
        let twin = std::fs::read(dir.join("webcheck-mirror.1.json")).unwrap();
        std::fs::write(dir.join("twin.json"), twin).unwrap();
        let (result, out) = site.run(&["list"]);
        result.unwrap();
        assert_eq!(out.len(), 4);
        assert!(
            out[1].starts_with("record=broken.json state=refused reason=\"not a record: "),
            "{}",
            out[1]
        );
        assert!(out[2].ends_with(" state=refused reason=\"webcheck-mirror 1 is registered twice (also in webcheck-mirror.1.json)\""), "{}", out[2]);
        assert!(out[3].ends_with(" state=refused reason=\"webcheck-mirror 1 is registered twice (also in twin.json)\""), "{}", out[3]);
        let manifest = site.kit("kit.json", vec![site.mirror()], &[0, 1], |_| {});
        let (result, out) = site.status(&manifest);
        result.unwrap();
        assert!(out[0].contains(" converged=false "), "{}", out[0]);
        assert_eq!(out.len(), 4);
        assert!(out[1].starts_with("component=- instance=- build=- wanted=- state=refused reason=\"records/broken.json: not a record"), "{}", out[1]);
    }

    /// The usage: a mistake is exit 2; --help and --version print and succeed; a relative
    /// state folder is refused.
    #[test]
    fn usage_help_and_version() {
        let site = Site::new();
        let env = site.env();
        let mut out = Vec::new();
        let err = run(["prro-updater", "frobnicate"], &env, &mut out).unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);
        assert!(err.message.contains("frobnicate"), "{}", err.message);
        let err = run(["prro-updater"], &env, &mut out).unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);
        assert!(out.is_empty());
        run(["prro-updater", "--version"], &env, &mut out).unwrap();
        assert_eq!(out, vec![format!("prro-updater {VERSION}")]);
        out.clear();
        run(["prro-updater", "--help"], &env, &mut out).unwrap();
        assert!(out.iter().any(|l| l.contains("status")), "{out:?}");
        assert!(VERSION.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(VERSION.ends_with(&format!("({OWN_TARGET})")));
        let err = run(
            ["prro-updater", "--state", "relative/state", "list"],
            &env,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            Failure {
                code: EXIT_REFUSED,
                message: "the state folder relative/state is not an absolute path".into()
            }
        );
    }

    /// Without --state and --config the platform's folders are used. (Unix: the Linux layout's
    /// paths are absolute only there.)
    #[cfg(unix)]
    #[test]
    fn the_platforms_folders_are_the_default() {
        let site = Site::new();
        let env = site.env();
        let err = run(["prro-updater", "list"], &env, &mut Vec::new()).unwrap_err();
        assert!(
            err.message
                .starts_with("the configuration /etc/prro-updater/config.json: "),
            "{}",
            err.message
        );
        let err = run(
            ["prro-updater", "forget", "--id", "zz-none"],
            &env,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "refused: forget zz-none 1: no record of zz-none 1"
        );
        let mut windows = site.env();
        windows.os = Os::Windows;
        windows.env_var = |name| (name == "ProgramData").then(|| OsString::from("D:\\PD"));
        let err = run(["prro-updater", "list"], &windows, &mut Vec::new()).unwrap_err();
        assert!(
            err.message.starts_with("the state folder D:\\PD"),
            "{}",
            err.message
        );
    }

    thread_local! {
        /// The environment a probe test's `Env` reads (`Env::env_var` is a plain `fn`).
        static VARS: RefCell<Vec<(&'static str, OsString)>> = const { RefCell::new(Vec::new()) };
    }

    fn test_var(name: &str) -> Option<OsString> {
        VARS.with(|vars| {
            vars.borrow()
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, value)| value.clone())
        })
    }

    /// The Windows layout with `ProgramData` a temporary folder: the state folder is
    /// `<it>/Prro/updater`, the probe's `<it>/Prro/updater/probe`.
    fn windows_env(site: &Site, program_data: &Path) -> (Env, PathBuf) {
        VARS.with(|vars| {
            *vars.borrow_mut() = vec![
                ("ProgramData", program_data.as_os_str().to_owned()),
                ("USERNAME", "PC$".into()),
                ("USERDOMAIN", "WORKGROUP".into()),
            ]
        });
        let mut env = site.env();
        env.os = Os::Windows;
        env.own_target = "x86_64-pc-windows-gnu".into();
        env.env_var = test_var;
        let probe_dir = program_data.join("Prro").join("updater").join(PROBE_DIR);
        (env, probe_dir)
    }

    /// What a test's `Env` has for a scheduler until the test gives one: every call fails the
    /// test.
    struct NoneGiven;

    impl NoneGiven {
        fn refuse(&self) -> ! {
            panic!(
                "this test runs `probe scheduler` without giving a scheduler (`given(...)`); \
                 the system's scheduler is reached only by Env::real"
            )
        }
    }

    impl Scheduler for NoneGiven {
        fn create(&self, _: &JobSpec) -> Result<(), crate::scheduler::SchedulerError> {
            self.refuse()
        }
        fn run_now(&self, _: &str) -> Result<(), crate::scheduler::SchedulerError> {
            self.refuse()
        }
        fn read_back(
            &self,
            _: &str,
        ) -> Result<crate::scheduler::JobFacts, crate::scheduler::SchedulerError> {
            self.refuse()
        }
        fn protection(
            &self,
            _: &str,
        ) -> Result<crate::scheduler::Protection, crate::scheduler::SchedulerError> {
            self.refuse()
        }
        fn delete(&self, _: &str) -> Result<(), crate::scheduler::SchedulerError> {
            self.refuse()
        }
        fn exists(&self, _: &str) -> Result<bool, crate::scheduler::SchedulerError> {
            self.refuse()
        }
    }

    /// The scheduler a test gives its `Env`.
    fn given(scheduler: Rc<dyn Scheduler>) -> SchedulerFor {
        Rc::new(move |_: &Path| scheduler.clone())
    }

    /// A test's `Env` reaches no scheduler it was not given; and in the program's own code
    /// only `Env::real` reaches the system's (`this_platform`) — so `cargo test` on a register
    /// PC registers no job (the one opt-in test of the real thing is tests/scheduler_probe.rs).
    #[test]
    fn no_test_reaches_the_systems_scheduler_unless_it_says_so() {
        let site = Site::new();
        let (_t, program_data) = real_dir();
        // The Windows layout (a temporary ProgramData): the state folder is absolute on every
        // platform, so the command reaches the point where it asks for its scheduler.
        let (env, _) = windows_env(&site, &program_data);
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                ["prro-updater", "probe", "scheduler"],
                &env,
                &mut Vec::new(),
            )
        }));
        let payload = refused.expect_err("a test's Env reached a scheduler unasked");
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(message.contains("without giving a scheduler"), "{message}");
        let source = include_str!("cli.rs");
        let code = &source[..source.find("#[cfg(test)]\nmod tests {").unwrap()];
        assert_eq!(code.matches("this_platform(").count(), 1, "one call only");
        let real = &code[code.find("pub fn real() -> Env {").unwrap()..];
        let real = &real[..real.find("\n    }\n").unwrap()];
        assert!(real.contains("this_platform("), "and it is in Env::real");
        for (file, text) in [
            ("probe.rs", include_str!("probe.rs")),
            ("main.rs", include_str!("main.rs")),
            ("lib.rs", include_str!("lib.rs")),
        ] {
            assert!(!text.contains("this_platform("), "{file} calls it");
        }
    }

    /// A scheduler that does what it is asked; its job writes its mark as `probe-mark` would.
    fn marking_scheduler(probe_dir: &Path) -> FakeScheduler {
        let dir = probe_dir.to_path_buf();
        FakeScheduler {
            on_run: Some(Box::new(move |job: &JobSpec| {
                let now = "2026-12-19T10:00:00Z".parse().unwrap();
                write_mark(&dir, &job.arguments[2], &test_var, now).unwrap();
            })),
            ..FakeScheduler::default()
        }
    }

    /// `probe scheduler`: its lines in order, PROVEN, exit 0; the job was this program's and
    /// is gone, and nothing is left in the state folder.
    #[test]
    fn probe_scheduler_prints_its_lines_and_is_proven() {
        let site = Site::new();
        let (_t, program_data) = real_dir();
        let (mut env, probe_dir) = windows_env(&site, &program_data);
        let fake = Rc::new(marking_scheduler(&probe_dir));
        env.scheduler = given(fake.clone());
        let mut out = Vec::new();
        run(["prro-updater", "probe", "scheduler"], &env, &mut out).unwrap();
        assert_eq!(
            out,
            vec![
                "probe=scheduler",
                "platform=windows target=x86_64-pc-windows-gnu",
                "job=PrroUpdaterProbe-89abcdef",
                "created=yes",
                "run_now=yes",
                "mark=seen after 0.0 s, account WORKGROUP\\PC$",
                "read_back.action=exact",
                "read_back.account=system",
                "read_back.triggers=boot + every 15 minutes",
                "read_back.enabled=yes",
                "read_back.protection=system and administrators only",
                "removed=yes",
                "result=PROVEN",
            ]
        );
        assert!(fake.jobs.borrow().is_empty());
        assert!(fake
            .calls
            .borrow()
            .contains(&Call::Delete(PROBE_JOB.into())));
        assert!(!probe_dir.exists());
        assert!(!mark_file(&probe_dir, PROBE_NONCE).exists());
    }

    /// Not proven: the lines all the same, exit 1, stderr names the first thing missing; the
    /// wait is the one asked for.
    #[test]
    fn probe_scheduler_not_proven_exits_1_and_says_why() {
        let site = Site::new();
        let (_t, program_data) = real_dir();
        let (mut env, probe_dir) = windows_env(&site, &program_data);
        let fake = Rc::new(FakeScheduler::default());
        env.scheduler = given(fake.clone());
        let mut out = Vec::new();
        let err = run(
            ["prro-updater", "probe", "scheduler", "--wait-seconds", "5"],
            &env,
            &mut out,
        )
        .unwrap_err();
        assert_eq!(
            err,
            Failure {
                code: EXIT_REFUSED,
                message: "the scheduler is not proven on this PC: mark: not seen in 5 s".into()
            }
        );
        assert_eq!(out.len(), 13, "{out:?}");
        assert_eq!(out[5], "mark=not seen in 5 s");
        assert_eq!(out[12], "result=NOT PROVEN: mark: not seen in 5 s");
        assert_eq!(env.clock.now(), Duration::from_secs(5));
        assert!(fake.jobs.borrow().is_empty(), "the job is removed");
        assert!(!probe_dir.exists());
    }

    /// Off Windows there is no scheduler implementation yet: said, exit 1, nothing touched.
    /// (The Linux layout and the Linux platform's own scheduler, given explicitly: it is
    /// `Unsupported` whatever PC runs the test. Not on Windows, where the Linux layout's state
    /// folder is not an absolute path.)
    #[cfg(not(windows))]
    #[test]
    fn probe_scheduler_is_not_supported_off_windows_yet() {
        let site = Site::new();
        let mut env = site.env();
        env.scheduler = Rc::new(|dir: &Path| -> Rc<dyn Scheduler> {
            Rc::from(this_platform(Os::Linux, &|_: &str| None, dir))
        });
        let mut out = Vec::new();
        let err = run(["prro-updater", "probe", "scheduler"], &env, &mut out).unwrap_err();
        assert_eq!(
            err,
            Failure {
                code: EXIT_REFUSED,
                message: "the scheduler probe is not supported on this platform yet".into()
            }
        );
        assert_eq!(out[1], "platform=linux target=x86_64-unknown-linux-gnu");
        assert_eq!(out[3], "created=no: not supported on this platform yet");
        assert_eq!(
            out.last().unwrap(),
            "result=NOT SUPPORTED on this platform yet"
        );
    }

    #[test]
    fn probe_usage_mistakes_exit_2() {
        let site = Site::new();
        let (_t, program_data) = real_dir();
        let (env, probe_dir) = windows_env(&site, &program_data);
        for args in [
            vec!["probe"],
            vec!["probe", "scheduler", "--wait-seconds", "4"],
            vec!["probe", "scheduler", "--wait-seconds", "601"],
            vec!["probe", "scheduler", "--wait-seconds", "x"],
            vec!["--state", "/tmp/x", "probe", "scheduler"],
            vec!["--config", "/tmp/x", "probe", "scheduler"],
            vec!["--state", "/tmp/x", "probe-mark", "--nonce", PROBE_NONCE],
            vec!["probe-mark"],
        ] {
            let mut words = vec!["prro-updater"];
            words.extend(args.iter());
            let err = run(words, &env, &mut Vec::new()).unwrap_err();
            assert_eq!(err.code, EXIT_USAGE, "{args:?}: {}", err.message);
        }
        assert!(!probe_dir.exists(), "nothing written");
        // The ends of the range are taken.
        let fake = Rc::new(FakeScheduler::default());
        let mut env = env;
        env.scheduler = given(fake);
        for wait in ["5", "600"] {
            let mut out = Vec::new();
            let err = run(
                ["prro-updater", "probe", "scheduler", "--wait-seconds", wait],
                &env,
                &mut out,
            )
            .unwrap_err();
            assert_eq!(err.code, EXIT_REFUSED, "{wait}");
            assert_eq!(out[5], format!("mark=not seen in {wait} s"));
        }
    }

    /// `probe-mark` writes its mark into the probe folder of the platform's state folder, and
    /// a nonce that is not 32 lowercase hex digits — a path separator above all — is a usage
    /// error with nothing written.
    #[test]
    fn probe_mark_writes_its_mark_and_refuses_a_bad_nonce() {
        let site = Site::new();
        let (_t, program_data) = real_dir();
        let (env, probe_dir) = windows_env(&site, &program_data);
        std::fs::create_dir_all(&probe_dir).unwrap();
        for nonce in [
            "89abcdef0123456789abcdef0123/567",
            "89abcdef0123456789abcdef0123\\567",
            "89abcdef0123456789abcdef0123..67",
            "..\\..\\..\\..\\..\\..\\..\\..\\..\\x",
            "89ABCDEF0123456789abcdef01234567",
            "89abcdef0123456789abcdef0123456",
            "89abcdef0123456789abcdef012345678",
            "",
        ] {
            let err = run(
                ["prro-updater", "probe-mark", "--nonce", nonce],
                &env,
                &mut Vec::new(),
            )
            .unwrap_err();
            assert_eq!(err.code, EXIT_USAGE, "{nonce:?}: {}", err.message);
        }
        assert_eq!(std::fs::read_dir(&probe_dir).unwrap().count(), 0);
        let mut out = Vec::new();
        run(
            ["prro-updater", "probe-mark", "--nonce", PROBE_NONCE],
            &env,
            &mut out,
        )
        .unwrap();
        let mark = mark_file(&probe_dir, PROBE_NONCE);
        assert_eq!(out, vec![format!("mark={}", mark.display())]);
        let value: Value = serde_json::from_slice(&std::fs::read(&mark).unwrap()).unwrap();
        assert_eq!(value["nonce"], json!(PROBE_NONCE));
        assert_eq!(value["username"], json!("PC$"));
        assert_eq!(value["userdomain"], json!("WORKGROUP"));
        assert_eq!(value["time"], json!("2027-02-01T00:00:00+00:00"));
        // Once only.
        let err = run(
            ["prro-updater", "probe-mark", "--nonce", PROBE_NONCE],
            &env,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(err.code, EXIT_REFUSED);
        assert!(
            err.message.starts_with("refused: probe-mark: "),
            "{}",
            err.message
        );
        // Hidden from --help; `probe` is listed.
        let mut help = Vec::new();
        run(["prro-updater", "--help"], &env, &mut help).unwrap();
        assert!(
            help.iter().any(|l| l.trim_start().starts_with("probe ")),
            "{help:?}"
        );
        assert!(!help.iter().any(|l| l.contains("probe-mark")), "{help:?}");
    }
}
