//! The kit's release tool (for us, not for the register PC). Its logic — and its tests — are
//! the library's `release` module; this is only the command line.
//!
//! ```text
//! # write kit.json from a description: the files hashed, the serial one above the previous
//! # manifest of the channel (--first for the channel's first release), checked by the same
//! # parser the update service reads it with.
//! cargo run -p prro-updater --example kit_release -- write --description kit-0.2.5.json \
//!     --out-dir release/kit-0.2.5 --previous release/kit-0.2.4/kit.json [--serial N --force]
//!
//! # sign its exact bytes: one line appended to kit.json.sig — once by each key.
//! cargo run -p prro-updater --example kit_release -- sign --key <key file> \
//!     --manifest release/kit-0.2.5/kit.json
//!
//! # which keys of the trust root verify; refused (non-zero exit) below two distinct keys.
//! cargo run -p prro-updater --example kit_release -- verify --manifest release/kit-0.2.5/kit.json
//! ```
//!
//! The keys are the gateway's release keys (`cargo run -p prro --example update_sign -- keygen
//! / pubkey`). In a `test-support` build `verify` asks the rehearsal root
//! `PRRO_TEST_RELEASE_ROOT` names, when it names one. No key is ever kept in the repository.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use prro_release_trust::{release_root, with_suffix};
use prro_updater::release::{previous_of, sign_kit, verify_kit, write_kit};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write `<out-dir>/kit.json` from a description.
    Write {
        /// The description (JSON); a variant's `file` is relative to its folder.
        #[arg(long)]
        description: PathBuf,
        /// Where `kit.json` is written (it is never overwritten).
        #[arg(long)]
        out_dir: PathBuf,
        /// The last published `kit.json` of the channel: the serial is counted from it.
        #[arg(long, required_unless_present = "first", conflicts_with = "first")]
        previous: Option<PathBuf>,
        /// The channel's first release: serial 1.
        #[arg(long)]
        first: bool,
        /// A serial other than one above the previous (needs --force).
        #[arg(long)]
        serial: Option<u64>,
        /// Allow --serial to jump (never back, at most a million).
        #[arg(long)]
        force: bool,
    },
    /// Sign a kit manifest's exact bytes: one line appended to its signature file.
    Sign {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
        /// The signature file (default: the manifest's path with `.sig` appended).
        #[arg(long)]
        append: Option<PathBuf>,
    },
    /// Which keys of the trust root verify a kit manifest; refused below two distinct keys.
    Verify {
        #[arg(long)]
        manifest: PathBuf,
        /// The signature file (default: the manifest's path with `.sig` appended).
        #[arg(long)]
        sig: Option<PathBuf>,
    },
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn run(cmd: Cmd, out: &mut Vec<String>) -> Result<(), String> {
    match cmd {
        Cmd::Write {
            description,
            out_dir,
            previous,
            first: _,
            serial,
            force,
        } => {
            let previous = match previous {
                Some(path) => Some(previous_of(&read(&path)?)?),
                None => None,
            };
            let base = description
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let issued_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let (bytes, kit) = write_kit(
                &read(&description)?,
                &base,
                previous.as_ref(),
                serial,
                force,
                &issued_at,
            )?;
            std::fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
            let path = out_dir.join("kit.json");
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .and_then(|mut f| {
                    use std::io::Write;
                    f.write_all(&bytes).and_then(|()| f.sync_all())
                })
                .map_err(|e| {
                    format!(
                        "{}: {e} (a kit manifest is never overwritten)",
                        path.display()
                    )
                })?;
            out.push(format!(
                "{} written: kit {} channel {} serial {}, {} bytes; sign it with each key \
                 (kit_release sign --key <key file> --manifest {})",
                path.display(),
                kit.kit,
                kit.channel,
                kit.serial,
                bytes.len(),
                path.display()
            ));
            Ok(())
        }
        Cmd::Sign {
            key,
            manifest,
            append,
        } => {
            let append = append.unwrap_or_else(|| with_suffix(&manifest, ".sig"));
            sign_kit(&key, &manifest, &append, out)
        }
        Cmd::Verify { manifest, sig } => {
            let sig = sig.unwrap_or_else(|| with_suffix(&manifest, ".sig"));
            verify_kit(&release_root(), &manifest, &sig, out)
        }
    }
}

fn main() -> ExitCode {
    let mut out = Vec::new();
    let result = run(Cli::parse().cmd, &mut out);
    for line in &out {
        println!("{line}");
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("kit_release: {why}");
            ExitCode::FAILURE
        }
    }
}
