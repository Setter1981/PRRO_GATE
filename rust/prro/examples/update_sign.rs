//! Self-update release tool (for us, not for the register PC).
//!
//! ```text
//! # once: a release key pair. The PRIVATE key goes to the file (owner-only); the public
//! # key is printed as the line to add to `RELEASE_PUBLIC_KEYS` (rust/prro/src/update/manifest.rs).
//! cargo run -p prro --example update_sign -- keygen --out /secure/place/prro-release.key
//!
//! # every release: the manifest for a built package, signed.
//! cargo run -p prro --example update_sign -- sign --key /secure/place/prro-release.key \
//!     --package target/x86_64-pc-windows-gnu/release/prro.exe --version 0.2.0 \
//!     --urgency normal --target x86_64-pc-windows-gnu --out-dir release/0.2.0 \
//!     [--url prro-0.2.0.exe] [--min-from 0.1.0] [--notes "what changed"]
//! ```
//!
//! `sign` writes `<out-dir>/manifest.json` and `<out-dir>/manifest.json.sig`, then checks the
//! signature it wrote with the key's public half. Upload both, and the package under the name
//! `--url` gives (default: the package's file name), beside them. No key is ever kept in the
//! repository.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use prro::update::manifest::{
    generate_key_pair, manifest_for_package, public_key_of, sign_manifest, signature_verifies,
    to_hex, ReleaseFacts, Urgency, Version,
};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Generate a release key pair; the private key (PKCS#8) is written to `--out`.
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Write and sign the manifest of a package.
    Sign {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        package: PathBuf,
        #[arg(long)]
        version: Version,
        /// `normal` or `urgent`.
        #[arg(long)]
        urgency: String,
        /// The target triple the package was built for.
        #[arg(long)]
        target: String,
        #[arg(long)]
        out_dir: PathBuf,
        /// Where the package is, as the gateway will ask for it: a name beside the manifest
        /// or a full `https://` address. Default: the package's file name.
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        min_from: Option<Version>,
        #[arg(long, default_value = "")]
        notes: String,
    },
}

fn main() -> Result<(), String> {
    match Cli::parse().cmd {
        Cmd::Keygen { out } => {
            if out.exists() {
                return Err(format!("{} exists; not overwritten", out.display()));
            }
            let (pkcs8, public) = generate_key_pair()?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            use std::io::Write;
            opts.open(&out)
                .and_then(|mut f| f.write_all(&pkcs8).and_then(|()| f.sync_all()))
                .map_err(|e| format!("{}: {e}", out.display()))?;
            let bytes: Vec<String> = public.iter().map(|b| format!("0x{b:02x}")).collect();
            println!(
                "private key written to {} (keep it off the repository)",
                out.display()
            );
            println!("public key: {}", to_hex(&public));
            println!("add to RELEASE_PUBLIC_KEYS:\n    [{}],", bytes.join(", "));
            Ok(())
        }
        Cmd::Sign {
            key,
            package,
            version,
            urgency,
            target,
            out_dir,
            url,
            min_from,
            notes,
        } => {
            let urgency = match urgency.as_str() {
                "normal" => Urgency::Normal,
                "urgent" => Urgency::Urgent,
                other => return Err(format!("--urgency {other:?}: normal or urgent")),
            };
            let pkcs8 = std::fs::read(&key).map_err(|e| format!("{}: {e}", key.display()))?;
            let url = match url {
                Some(u) => u,
                None => package
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .ok_or("--package has no file name")?,
            };
            let facts = ReleaseFacts {
                version,
                urgency,
                package_url: url,
                target,
                min_from_version: min_from,
                notes,
                issued_at: chrono::Utc::now().to_rfc3339(),
            };
            let manifest = manifest_for_package(&package, &facts)
                .map_err(|e| format!("{}: {e}", package.display()))?;
            let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
            let signature = sign_manifest(&pkcs8, &bytes)?;
            if !signature_verifies(&public_key_of(&pkcs8)?, &bytes, &signature) {
                return Err("the signature just made does not verify".into());
            }
            std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
            let m = out_dir.join("manifest.json");
            std::fs::write(&m, &bytes).map_err(|e| e.to_string())?;
            std::fs::write(out_dir.join("manifest.json.sig"), &signature)
                .map_err(|e| e.to_string())?;
            println!(
                "{} written and signed: {} {} for {}, {} bytes, sha256 {}",
                m.display(),
                manifest.version,
                urgency.as_str(),
                manifest.target,
                manifest.package_size,
                manifest.package_sha256
            );
            Ok(())
        }
    }
}
