//! Self-update release tool (for us, not for the register PC).
//!
//! ```text
//! # once per key: a release key pair. The PRIVATE key goes to the file (owner-only); the
//! # public key is printed, with its line for the trust root (`RELEASE_ROOT_KEYS` in
//! # rust/prro-release-trust/src/root.rs) — added there only by a reviewed change.
//! cargo run -p prro --example update_sign -- keygen --out /secure/place/prro-release.key
//!
//! # the public half of a key file, as `keygen` printed it (to compare with the source).
//! cargo run -p prro --example update_sign -- pubkey --key /secure/place/prro-release.key
//!
//! # every release: the manifest for a built package, signed.
//! cargo run -p prro --example update_sign -- sign --key /secure/place/prro-release.key \
//!     --package target/x86_64-pc-windows-gnu/release/prro.exe --version 0.2.0 \
//!     --urgency normal --target x86_64-pc-windows-gnu --out-dir release/0.2.0 \
//!     [--url prro-0.2.0.exe] [--min-from 0.1.0] [--notes "what changed"]
//!
//! # a second signature over the SAME bytes: one line appended to a signature file.
//! cargo run -p prro --example update_sign -- countersign --key <key file> \
//!     --manifest release/0.2.0/manifest.json --append release/0.2.0/manifest.json.sig2
//!
//! # which keys of the trust root verify; refused (non-zero exit) below two distinct keys.
//! cargo run -p prro --example update_sign -- verify --manifest release/0.2.0/manifest.json \
//!     --sig release/0.2.0/manifest.json.sig --sig2 release/0.2.0/manifest.json.sig2
//! ```
//!
//! `sign` writes `<out-dir>/manifest.json` and `<out-dir>/manifest.json.sig`, then checks the
//! signature it wrote with the key's public half. Upload both, and the package under the name
//! `--url` gives (default: the package's file name), beside them. No key is ever kept in the
//! repository.
//!
//! `countersign` reads the manifest as bytes and never writes it; it appends exactly one line
//! `ed25519 <128 hex>` to the signature file (creating it when absent), after checking that the
//! file it appends to is a signature file and stays one. `verify` reads every `--sig` / `--sig2`
//! file as a signature file of one or more lines and asks the trust root — in a `test-support`
//! build the rehearsal root `PRRO_TEST_RELEASE_ROOT` names, when it names one — which of its
//! keys verify: by fingerprint (the first 16 hex digits of the public key), never anything
//! private.

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use prro::update::manifest::{
    generate_key_pair, manifest_for_package, public_key_of, sign_manifest, signature_verifies,
    to_hex, Manifest, ReleaseFacts, Urgency, Version,
};
use prro_release_trust::{fingerprint, parse_signature_file, release_root, TrustRoot};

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
    /// Print the public half of a key file — the same lines `keygen` printed for it.
    Pubkey {
        #[arg(long)]
        key: PathBuf,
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
    /// Sign an existing manifest's exact bytes: append one line to a signature file.
    Countersign {
        #[arg(long)]
        key: PathBuf,
        /// The manifest, read as bytes and never written.
        #[arg(long)]
        manifest: PathBuf,
        /// The signature file to append the line to (created when absent).
        #[arg(long)]
        append: PathBuf,
    },
    /// Which keys of the trust root verify a manifest; refused below two distinct keys.
    Verify {
        #[arg(long)]
        manifest: PathBuf,
        /// A signature file (one or more lines). Repeat for several.
        #[arg(long, required = true)]
        sig: Vec<PathBuf>,
        /// Another signature file, read exactly as `--sig` (the second signature file).
        #[arg(long)]
        sig2: Vec<PathBuf>,
    },
}

fn main() -> Result<(), String> {
    let mut out = Vec::new();
    let result = run(Cli::parse().cmd, &release_root(), &mut out);
    for line in &out {
        println!("{line}");
    }
    result
}

/// Run one command: what it prints goes to `out` (printed by `main`, also when it fails);
/// `root` is the trust root `verify` asks.
fn run(cmd: Cmd, root: &TrustRoot, out: &mut Vec<String>) -> Result<(), String> {
    match cmd {
        Cmd::Keygen { out: file } => {
            if file.exists() {
                return Err(format!("{} exists; not overwritten", file.display()));
            }
            let (pkcs8, public) = generate_key_pair()?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(&file)
                .and_then(|mut f| f.write_all(&pkcs8).and_then(|()| f.sync_all()))
                .map_err(|e| format!("{}: {e}", file.display()))?;
            out.push(format!(
                "private key written to {} (keep it off the repository)",
                file.display()
            ));
            out.extend(public_half(&public));
            Ok(())
        }
        Cmd::Pubkey { key } => {
            let pkcs8 = std::fs::read(&key).map_err(|e| format!("{}: {e}", key.display()))?;
            let public = public_key_of(&pkcs8).map_err(|e| format!("{}: {e}", key.display()))?;
            out.extend(public_half(&public));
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
            out.push(format!(
                "{} written and signed: {} {} for {}, {} bytes, sha256 {}",
                m.display(),
                manifest.version,
                urgency.as_str(),
                manifest.target,
                manifest.package_size,
                manifest.package_sha256
            ));
            Ok(())
        }
        Cmd::Countersign {
            key,
            manifest,
            append,
        } => countersign(&key, &manifest, &append, out),
        Cmd::Verify {
            manifest,
            sig,
            sig2,
        } => verify(root, &manifest, sig.iter().chain(&sig2), out),
    }
}

/// The public half of a key, as `keygen` and `pubkey` print it: the hex (the line the
/// Windows update smoke reads), the fingerprint `verify` names the key by, and the key as a
/// Rust array for the trust root — never for `RELEASE_PUBLIC_KEYS` (design §9.5: a key there
/// installs a gateway by itself; it is the owner's key alone).
fn public_half(public: &[u8; 32]) -> Vec<String> {
    let bytes: Vec<String> = public.iter().map(|b| format!("0x{b:02x}")).collect();
    vec![
        format!("public key: {}", to_hex(public)),
        format!("fingerprint: {}", fingerprint(public)),
        "for the trust root only (RELEASE_ROOT_KEYS, rust/prro-release-trust/src/root.rs), by a \
         reviewed change; never into RELEASE_PUBLIC_KEYS, which is the owner's key alone:"
            .to_string(),
        format!("    [{}],", bytes.join(", ")),
    ]
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// `countersign` (module docs).
fn countersign(
    key: &Path,
    manifest: &Path,
    append: &Path,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let pkcs8 = read(key)?;
    let public = public_key_of(&pkcs8).map_err(|e| format!("{}: {e}", key.display()))?;
    let bytes = read(manifest)?;
    // A gateway manifest (not the package, not some other file given by mistake): what is
    // signed is named on the screen.
    let parsed: Manifest = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "{}: not a gateway release manifest ({e}); nothing was signed",
            manifest.display()
        )
    })?;
    let line = sign_manifest(&pkcs8, &bytes)?;
    if !signature_verifies(&public, &bytes, &line) {
        return Err("the signature just made does not verify".into());
    }
    let existing = match std::fs::read(append) {
        Ok(existing) => existing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("{}: {e}", append.display())),
    };
    // A file that does not end its last line gets the `\n` first: one more line, never a
    // longer one.
    let mut added = Vec::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        added.push(b'\n');
    }
    added.extend_from_slice(line.as_bytes());
    if !existing.is_empty() {
        parse_signature_file(&existing).map_err(|e| {
            format!(
                "{}: {e}; not a signature file, nothing was appended",
                append.display()
            )
        })?;
    }
    let after = [existing.as_slice(), added.as_slice()].concat();
    let lines_after = parse_signature_file(&after)
        .map(|f| f.lines.len() + f.ignored)
        .map_err(|e| {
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
        "{}: one ed25519 line appended, by key {}, over the exact bytes of {} ({} {} for {}, \
         {} bytes, sha256 {}); the manifest was not written",
        append.display(),
        fingerprint(&public),
        manifest.display(),
        parsed.version,
        parsed.urgency.as_str(),
        parsed.target,
        bytes.len(),
        to_hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes)),
    ));
    out.push(format!(
        "{} now has {lines_after} line{}",
        append.display(),
        if lines_after == 1 { "" } else { "s" }
    ));
    Ok(())
}

/// `verify` (module docs).
fn verify<'a>(
    root: &TrustRoot,
    manifest: &Path,
    signature_files: impl Iterator<Item = &'a PathBuf>,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let bytes = read(manifest)?;
    out.push(format!(
        "trust root: {} — {} key{}, {} distinct needed",
        if root.is_rehearsal() {
            "REHEARSAL (PRRO_TEST_RELEASE_ROOT, a test build)"
        } else {
            "compiled in"
        },
        root.keys().len(),
        if root.keys().len() == 1 { "" } else { "s" },
        root.threshold()
    ));
    let mut lines = Vec::new();
    for path in signature_files {
        let file = parse_signature_file(&read(path)?)
            .map_err(|e| format!("{}: {e}: refused", path.display()))?;
        out.push(format!(
            "{}: {} ed25519 line{}{}",
            path.display(),
            file.lines.len(),
            if file.lines.len() == 1 { "" } else { "s" },
            if file.ignored == 0 {
                String::new()
            } else {
                format!(
                    ", {} line{} of an unknown algorithm ignored",
                    file.ignored,
                    if file.ignored == 1 { "" } else { "s" }
                )
            }
        ));
        lines.extend(file.lines);
    }
    let verification = root.verify(&bytes, &lines);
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
    let found = verification.distinct_keys();
    let needed = verification.threshold();
    if verification.is_enough() {
        out.push(format!(
            "accepted: {found} distinct keys of the trust root verify ({needed} needed)"
        ));
        Ok(())
    } else {
        Err(format!(
            "refused: {found} distinct key{} of the trust root verif{}, {needed} needed",
            if found == 1 { "" } else { "s" },
            if found == 1 { "ies" } else { "y" }
        ))
    }
}

#[cfg(test)]
mod tests {
    //! The release tool's commands, driven as the command line drives them (`Cli` parses the
    //! same words), over throwaway keys in a temporary folder — nothing real.

    use super::*;

    struct Scratch {
        dir: tempfile::TempDir,
    }

    impl Scratch {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// Run the tool with `words` (as typed after `update_sign --`) against `root`.
        fn tool(&self, root: &TrustRoot, words: &[&str]) -> (Result<(), String>, Vec<String>) {
            let cli =
                Cli::try_parse_from(std::iter::once("update_sign").chain(words.iter().copied()))
                    .unwrap_or_else(|e| panic!("{words:?}: {e}"));
            let mut out = Vec::new();
            let result = run(cli.cmd, root, &mut out);
            (result, out)
        }

        /// `keygen --out <name>`: the key file's path and what it printed.
        fn keygen(&self, name: &str) -> (PathBuf, Vec<String>) {
            let file = self.path(name);
            let (r, out) = self.tool(&TrustRoot::production(), &["keygen", "--out", s(&file)]);
            r.unwrap();
            (file, out)
        }

        /// The public key a key file holds.
        fn public(&self, key: &Path) -> [u8; 32] {
            public_key_of(&std::fs::read(key).unwrap()).unwrap()
        }

        /// A manifest made by `sign` with `key`, in `<dir>/`.
        fn signed_release(&self, key: &Path, dir: &str) -> (PathBuf, PathBuf) {
            let package = self.path("prro.exe");
            std::fs::write(&package, b"the new program").unwrap();
            let out_dir = self.path(dir);
            let (r, _) = self.tool(
                &TrustRoot::production(),
                &[
                    "sign",
                    "--key",
                    s(key),
                    "--package",
                    s(&package),
                    "--version",
                    "0.2.0",
                    "--urgency",
                    "normal",
                    "--target",
                    "x86_64-test-target",
                    "--out-dir",
                    s(&out_dir),
                ],
            );
            r.unwrap();
            (
                out_dir.join("manifest.json"),
                out_dir.join("manifest.json.sig"),
            )
        }

        fn countersign(&self, key: &Path, manifest: &Path, append: &Path) -> Result<(), String> {
            self.tool(
                &TrustRoot::production(),
                &[
                    "countersign",
                    "--key",
                    s(key),
                    "--manifest",
                    s(manifest),
                    "--append",
                    s(append),
                ],
            )
            .0
        }
    }

    fn s(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    /// The private seed a key file holds (bytes 16..48 of ring's Ed25519 PKCS#8 document), in
    /// hex — what must never be on the screen.
    fn seed_hex(key: &Path) -> String {
        to_hex(&std::fs::read(key).unwrap()[16..48])
    }

    /// `pubkey` prints exactly the public half `keygen` printed for the same file — the
    /// lines after "private key written to".
    #[test]
    fn the_printed_public_half_equals_what_keygen_printed() {
        let scratch = Scratch::new();
        let (key, printed) = scratch.keygen("a.key");
        assert!(
            printed[0].starts_with("private key written to "),
            "{printed:?}"
        );
        let (r, shown) = scratch.tool(&TrustRoot::production(), &["pubkey", "--key", s(&key)]);
        r.unwrap();
        assert_eq!(shown, printed[1..].to_vec());
        assert_eq!(
            shown[0],
            format!("public key: {}", to_hex(&scratch.public(&key)))
        );
        // Another key file prints another public half.
        let (other, _) = scratch.keygen("b.key");
        let (_, shown_other) =
            scratch.tool(&TrustRoot::production(), &["pubkey", "--key", s(&other)]);
        assert_ne!(shown_other, shown);
    }

    /// `pubkey` of a file that is not a key prints nothing and fails.
    #[test]
    fn pubkey_of_a_file_that_is_not_a_key_fails() {
        let scratch = Scratch::new();
        let not_a_key = scratch.path("x");
        std::fs::write(&not_a_key, b"not a key").unwrap();
        let (r, shown) = scratch.tool(
            &TrustRoot::production(),
            &["pubkey", "--key", s(&not_a_key)],
        );
        assert!(r.unwrap_err().contains("not an Ed25519 PKCS#8 private key"));
        assert!(shown.is_empty());
    }

    /// `keygen` no longer invites adding a key to `RELEASE_PUBLIC_KEYS` (the build server's key
    /// and the spare must never go there): it points to the trust root and says the list is the
    /// owner's key alone. The `public key: <64 hex>` line the Windows smoke reads is kept.
    #[test]
    fn keygen_points_to_the_trust_root_not_to_release_public_keys() {
        let scratch = Scratch::new();
        let (key, printed) = scratch.keygen("c.key");
        let text = printed.join("\n");
        assert!(!text.contains("add to RELEASE_PUBLIC_KEYS"), "{text}");
        assert!(
            text.contains("for the trust root only (RELEASE_ROOT_KEYS"),
            "{text}"
        );
        assert!(
            text.contains("never into RELEASE_PUBLIC_KEYS, which is the owner's key alone"),
            "{text}"
        );
        let hex = to_hex(&scratch.public(&key));
        assert!(printed.contains(&format!("public key: {hex}")), "{text}");
        assert!(
            printed.contains(&format!("fingerprint: {}", &hex[..16])),
            "{text}"
        );
        // Nothing private on the screen.
        assert!(!text.contains(&seed_hex(&key)), "{text}");
        // An existing file is never overwritten.
        let (r, _) = scratch.tool(&TrustRoot::production(), &["keygen", "--out", s(&key)]);
        assert!(r.unwrap_err().contains("exists; not overwritten"));
    }

    /// `countersign` leaves the manifest byte for byte unchanged and appends EXACTLY ONE line
    /// to the signature file — creating it when absent, then one more line per run — every
    /// line over the manifest's exact bytes; the existing `.sig` written by `sign` is untouched.
    #[test]
    fn signing_existing_bytes_leaves_the_manifest_unchanged_and_appends_one_line() {
        let scratch = Scratch::new();
        let (a, _) = scratch.keygen("a.key");
        let (b, _) = scratch.keygen("b.key");
        let (manifest, sig) = scratch.signed_release(&a, "rel");
        let manifest_before = std::fs::read(&manifest).unwrap();
        let sig_before = std::fs::read(&sig).unwrap();
        let sig2 = scratch.path("rel/manifest.json.sig2");
        assert!(!sig2.exists());

        scratch.countersign(&b, &manifest, &sig2).unwrap();
        assert_eq!(std::fs::read(&manifest).unwrap(), manifest_before);
        let after_one = std::fs::read(&sig2).unwrap();
        let expected_b = sign_manifest(&std::fs::read(&b).unwrap(), &manifest_before).unwrap();
        assert_eq!(after_one, expected_b.as_bytes(), "exactly B's one line");

        scratch.countersign(&a, &manifest, &sig2).unwrap();
        assert_eq!(std::fs::read(&manifest).unwrap(), manifest_before);
        let after_two = std::fs::read(&sig2).unwrap();
        let expected_a = sign_manifest(&std::fs::read(&a).unwrap(), &manifest_before).unwrap();
        assert_eq!(
            after_two,
            [after_one.as_slice(), expected_a.as_bytes()].concat(),
            "the earlier bytes kept, exactly one line added"
        );
        assert_eq!(parse_signature_file(&after_two).unwrap().lines.len(), 2);
        let sig_after = std::fs::read(&sig).unwrap();
        assert_eq!(sig_after, sig_before, "`.sig` untouched");
        // A's line in the second file is the same line `sign` wrote into `.sig`: the same key
        // over the same bytes.
        assert_eq!(expected_a.as_bytes(), sig_before.as_slice());
    }

    /// Appending to a file whose last line has no `\n` adds the `\n` first — one more line,
    /// never a longer one; appending to an existing EMPTY file writes just the line.
    #[test]
    fn countersign_ends_an_unended_last_line_first() {
        let scratch = Scratch::new();
        let (a, _) = scratch.keygen("a.key");
        let (b, _) = scratch.keygen("b.key");
        let (manifest, sig) = scratch.signed_release(&a, "rel");
        let unended = scratch.path("unended.sig");
        let a_line = std::fs::read_to_string(&sig).unwrap();
        std::fs::write(&unended, a_line.trim_end()).unwrap();
        scratch.countersign(&b, &manifest, &unended).unwrap();
        let manifest_bytes = std::fs::read(&manifest).unwrap();
        let b_line = sign_manifest(&std::fs::read(&b).unwrap(), &manifest_bytes).unwrap();
        assert_eq!(
            std::fs::read_to_string(&unended).unwrap(),
            format!("{a_line}{b_line}")
        );
        let empty = scratch.path("empty.sig");
        std::fs::write(&empty, b"").unwrap();
        scratch.countersign(&b, &manifest, &empty).unwrap();
        assert_eq!(std::fs::read_to_string(&empty).unwrap(), b_line);
    }

    /// `countersign` appends nothing to a file that is not a signature file, nothing past 16
    /// lines, and signs nothing that is not a gateway manifest — every refusal leaves both
    /// files as they were.
    #[test]
    fn countersign_refuses_a_broken_signature_file_a_full_one_and_a_non_manifest() {
        let scratch = Scratch::new();
        let (a, _) = scratch.keygen("a.key");
        let (manifest, sig) = scratch.signed_release(&a, "rel");
        let line = std::fs::read_to_string(&sig).unwrap();
        let broken = "not a signature\n".to_string();
        let full = line.repeat(16);
        for (name, content, says) in [
            ("broken.sig", broken, "not a signature file"),
            ("full.sig", full, "with one more line"),
        ] {
            let file = scratch.path(name);
            std::fs::write(&file, &content).unwrap();
            let r = scratch.countersign(&a, &manifest, &file);
            assert!(r.as_ref().unwrap_err().contains(says), "{name}: {r:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), content, "{name}");
        }
        let fifteen = scratch.path("fifteen.sig");
        std::fs::write(&fifteen, line.repeat(15)).unwrap();
        scratch.countersign(&a, &manifest, &fifteen).unwrap();
        let after = parse_signature_file(&std::fs::read(&fifteen).unwrap()).unwrap();
        assert_eq!(after.lines.len(), 16);

        let package = scratch.path("prro.exe");
        let package_before = std::fs::read(&package).unwrap();
        let sig2 = scratch.path("never.sig2");
        let r = scratch.countersign(&a, &package, &sig2);
        assert!(r.unwrap_err().contains("not a gateway release manifest"));
        assert!(!sig2.exists());
        assert_eq!(std::fs::read(&package).unwrap(), package_before);
    }

    /// A rehearsal root of three throwaway keys and their key files.
    fn rehearsal(scratch: &Scratch) -> (TrustRoot, PathBuf, PathBuf, PathBuf) {
        let (a, _) = scratch.keygen("a.key");
        let (b, _) = scratch.keygen("b.key");
        let (c, _) = scratch.keygen("c.key");
        let keys = vec![scratch.public(&a), scratch.public(&b), scratch.public(&c)];
        (TrustRoot::rehearsal(keys), a, b, c)
    }

    fn verify_words<'a>(manifest: &'a Path, sig: &'a Path, sig2: &'a Path) -> Vec<&'a str> {
        vec![
            "verify",
            "--manifest",
            s(manifest),
            "--sig",
            s(sig),
            "--sig2",
            s(sig2),
        ]
    }

    /// `verify` accepts two distinct keys of the root across the two files (A in `.sig`, B in
    /// `.sig2`) and names exactly the keys that verify, by fingerprint.
    #[test]
    fn verify_accepts_two_distinct_keys_of_the_root_and_names_them() {
        let scratch = Scratch::new();
        let (root, a, b, c) = rehearsal(&scratch);
        let (manifest, sig) = scratch.signed_release(&a, "rel");
        let sig2 = scratch.path("rel/manifest.json.sig2");
        scratch.countersign(&b, &manifest, &sig2).unwrap();
        let (r, out) = scratch.tool(&root, &verify_words(&manifest, &sig, &sig2));
        assert_eq!(r, Ok(()), "{out:?}");
        let fp = |k: &Path| fingerprint(&scratch.public(k));
        let header = "trust root: REHEARSAL (PRRO_TEST_RELEASE_ROOT, a test build) — 3 keys, \
                      2 distinct needed";
        for shown in [
            header.to_string(),
            format!("key {}: verifies", fp(&a)),
            format!("key {}: verifies", fp(&b)),
            format!("key {}: does not verify", fp(&c)),
            "accepted: 2 distinct keys of the trust root verify (2 needed)".to_string(),
        ] {
            assert!(out.contains(&shown), "{shown:?} not in {out:?}");
        }
        // Nothing private on the screen: no key file's bytes.
        let text = out.join("\n");
        for k in [&a, &b, &c] {
            assert!(!text.contains(&seed_hex(k)), "{text}");
        }
    }

    /// `verify` refuses (an error, which `main` turns into a non-zero exit) one key alone, the
    /// same key twice, and a key outside the root beside one of the root's — still printing
    /// which keys verify.
    #[test]
    fn verify_refuses_one_key_the_same_key_twice_and_a_key_outside_the_root() {
        let scratch = Scratch::new();
        let (root, a, _b, _c) = rehearsal(&scratch);
        let (stranger, _) = scratch.keygen("stranger.key");
        let (manifest, sig) = scratch.signed_release(&a, "rel");
        let fp_a = fingerprint(&scratch.public(&a));

        // One key alone: `.sig` only.
        let alone = ["verify", "--manifest", s(&manifest), "--sig", s(&sig)];
        let (r, out) = scratch.tool(&root, &alone);
        assert_eq!(
            r,
            Err("refused: 1 distinct key of the trust root verifies, 2 needed".to_string())
        );
        assert!(out.contains(&format!("key {fp_a}: verifies")), "{out:?}");

        // The same key twice: A in `.sig` and A again in `.sig2`.
        let twice = scratch.path("rel/twice.sig2");
        scratch.countersign(&a, &manifest, &twice).unwrap();
        let (r, _) = scratch.tool(&root, &verify_words(&manifest, &sig, &twice));
        assert_eq!(
            r,
            Err("refused: 1 distinct key of the trust root verifies, 2 needed".to_string())
        );

        // A key outside the root: A in `.sig`, the stranger in `.sig2`.
        let outside = scratch.path("rel/outside.sig2");
        scratch.countersign(&stranger, &manifest, &outside).unwrap();
        let (r, out) = scratch.tool(&root, &verify_words(&manifest, &sig, &outside));
        assert_eq!(
            r,
            Err("refused: 1 distinct key of the trust root verifies, 2 needed".to_string())
        );
        let fp_s = fingerprint(&scratch.public(&stranger));
        assert!(
            !out.join("\n").contains(&fp_s),
            "a key outside the root is not named: {out:?}"
        );

        // No key of the root: the stranger alone.
        let stranger_alone = ["verify", "--manifest", s(&manifest), "--sig", s(&outside)];
        let (r, _) = scratch.tool(&root, &stranger_alone);
        assert_eq!(
            r,
            Err("refused: 0 distinct keys of the trust root verify, 2 needed".to_string())
        );
    }

    /// The production root (keys A, B and C, two needed) accepts nothing made with keys that
    /// are not its own: every key of the root is shown as not verifying.
    #[test]
    fn verify_with_the_production_root_accepts_nothing() {
        let scratch = Scratch::new();
        let (a, _) = scratch.keygen("a.key");
        let (b, _) = scratch.keygen("b.key");
        let (manifest, sig) = scratch.signed_release(&a, "rel");
        let sig2 = scratch.path("rel/manifest.json.sig2");
        scratch.countersign(&b, &manifest, &sig2).unwrap();
        let words = verify_words(&manifest, &sig, &sig2);
        let (r, out) = scratch.tool(&TrustRoot::production(), &words);
        assert_eq!(
            r,
            Err("refused: 0 distinct keys of the trust root verify, 2 needed".to_string())
        );
        assert!(
            out.contains(&"trust root: compiled in — 3 keys, 2 distinct needed".to_string()),
            "{out:?}"
        );
        for fingerprint in ["49de7e5f30f45e56", "b9c1aca56f5f091a", "7456353f3033e07f"] {
            assert!(
                out.contains(&format!("key {fingerprint}: does not verify")),
                "{out:?}"
            );
        }
    }

    /// `verify` reads every file as a signature file: a malformed one is refused with the
    /// reason; a line of an unknown algorithm is counted as ignored and counts toward nothing.
    #[test]
    fn verify_refuses_a_malformed_file_and_ignores_an_unknown_algorithm() {
        let scratch = Scratch::new();
        let (root, a, b, _c) = rehearsal(&scratch);
        let (manifest, sig) = scratch.signed_release(&a, "rel");
        let malformed = scratch.path("rel/malformed.sig2");
        std::fs::write(&malformed, "ed25519 00\n").unwrap();
        let (r, _) = scratch.tool(&root, &verify_words(&manifest, &sig, &malformed));
        let e = r.unwrap_err();
        assert!(
            e.contains("an `ed25519` signature is 128 hex digits") && e.ends_with("refused"),
            "{e}"
        );

        let with_unknown = scratch.path("rel/unknown.sig2");
        std::fs::write(&with_unknown, "future-alg 00ff\n").unwrap();
        scratch.countersign(&b, &manifest, &with_unknown).unwrap();
        let (r, out) = scratch.tool(&root, &verify_words(&manifest, &sig, &with_unknown));
        assert_eq!(r, Ok(()), "{out:?}");
        assert!(
            out.contains(&format!(
                "{}: 1 ed25519 line, 1 line of an unknown algorithm ignored",
                with_unknown.display()
            )),
            "{out:?}"
        );
        let unknown_only = scratch.path("rel/unknown-only.sig2");
        std::fs::write(&unknown_only, "future-alg 00ff\nother 0011\n").unwrap();
        let (r, out) = scratch.tool(&root, &verify_words(&manifest, &sig, &unknown_only));
        assert!(
            r.unwrap_err().starts_with("refused: 1 distinct key"),
            "{out:?}"
        );
        assert!(
            out.contains(&format!(
                "{}: 0 ed25519 lines, 2 lines of an unknown algorithm ignored",
                unknown_only.display()
            )),
            "{out:?}"
        );
    }

    /// `verify` needs at least one `--sig`.
    #[test]
    fn verify_needs_a_signature_file() {
        let parsed = Cli::try_parse_from(["update_sign", "verify", "--manifest", "m.json"]);
        assert!(parsed.is_err());
    }

    /// The two manifests are mutually unreadable (design §3.1; the update service's side is
    /// pinned in prro-updater): a kit manifest has no `schema_version`, so the gateway's own
    /// check refuses it as malformed even when a release key signed it; a kit's signature file
    /// of two lines is not the gateway's one-line `.sig`; and `countersign` signs no kit.
    #[test]
    fn a_kit_manifest_is_not_a_gateway_release_manifest() {
        use prro::update::manifest::{verify_manifest, Refusal, Trust};
        let scratch = Scratch::new();
        let (key, _) = scratch.keygen("k.key");
        let (other, _) = scratch.keygen("o.key");
        let kit = br#"{"kit_schema":1,"kit":"0.2.5","channel":"pilot","serial":41,"issued_at":"2027-01-15T18:00:00Z","updater":{"build":"0.2.4+1a2b3c4d","variants":{}},"components":[]}"#;
        let line = sign_manifest(&std::fs::read(&key).unwrap(), kit).unwrap();
        let trust = Trust::for_test(
            vec![scratch.public(&key)],
            "0.1.0".parse().unwrap(),
            "x86_64-test-target",
        );
        match verify_manifest(&trust, kit, &line) {
            Err(Refusal::Malformed(why)) => assert!(why.contains("schema_version"), "{why}"),
            other => panic!("{other:?}"),
        }
        let two_lines = format!(
            "{line}{}",
            sign_manifest(&std::fs::read(&other).unwrap(), kit).unwrap()
        );
        assert_eq!(
            verify_manifest(&trust, kit, &two_lines),
            Err(Refusal::MalformedSignature)
        );
        let manifest = scratch.path("kit.json");
        std::fs::write(&manifest, kit).unwrap();
        let sig = scratch.path("kit.json.sig");
        let refused = scratch.countersign(&key, &manifest, &sig).unwrap_err();
        assert!(
            refused.contains("not a gateway release manifest"),
            "{refused}"
        );
        assert!(!sig.exists());
    }
}
