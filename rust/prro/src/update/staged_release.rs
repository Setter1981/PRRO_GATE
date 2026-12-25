//! The staged release on disk: the three signed files a check accepted — `manifest.json`, its
//! `.sig` and its `.sig2`, exactly as fetched — kept in `<staging>/staged/` beside the verified
//! package (`<staging>/prro-<version>.pkg`), so that a START can verify the release again and
//! install it before it serves, without the network
//! (`controller::UpdateController::install_at_start`).
//!
//! Nothing here is trusted: the files are verified again at every use by the same functions the
//! check uses. Written when a check stages a release (the manifest last, each file atomically:
//! temporary name, then a rename), so a start that reads the manifest finds the other two of
//! the same release or none; read as "absent or incomplete" whenever anything is missing.

use std::path::{Path, PathBuf};

/// The folder of the staged release's signed files.
pub fn dir_in(staging_dir: &Path) -> PathBuf {
    staging_dir.join("staged")
}

const MANIFEST: &str = "manifest.json";
const SIG: &str = "manifest.json.sig";
const SIG2: &str = "manifest.json.sig2";

fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Keep the signed files of the release just staged (replacing those of an earlier one).
pub fn store(dir: &Path, manifest: &[u8], sig: &str, sig2: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // The manifest goes LAST: one that is there has its signature files beside it.
    let _ = std::fs::remove_file(dir.join(MANIFEST));
    write_atomically(&dir.join(SIG), sig.as_bytes())?;
    write_atomically(&dir.join(SIG2), sig2)?;
    write_atomically(&dir.join(MANIFEST), manifest)
}

/// Forget the staged release: a start finds none. The manifest goes FIRST — without it the rest
/// is nothing. (The package stays where it is: unnamed by a manifest, nothing installs it.)
pub fn remove(dir: &Path) -> std::io::Result<()> {
    for name in [MANIFEST, SIG, SIG2] {
        match std::fs::remove_file(dir.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// The staged release's signed files —`(manifest bytes, .sig text, .sig2 bytes)` — or `None`
/// when any of them is missing or unreadable (absent or incomplete).
pub fn load(dir: &Path) -> Option<(Vec<u8>, String, Vec<u8>)> {
    let manifest = std::fs::read(dir.join(MANIFEST)).ok()?;
    let sig = String::from_utf8(std::fs::read(dir.join(SIG)).ok()?).ok()?;
    let sig2 = std::fs::read(dir.join(SIG2)).ok()?;
    Some((manifest, sig, sig2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_stored_is_loaded_and_anything_missing_is_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir_in(dir.path());
        assert_eq!(load(&staged), None, "nothing staged");
        store(&staged, b"{\"m\":1}", "ed25519 aa", b"ed25519 bb\n").unwrap();
        assert_eq!(
            load(&staged),
            Some((
                b"{\"m\":1}".to_vec(),
                "ed25519 aa".to_string(),
                b"ed25519 bb\n".to_vec()
            ))
        );
        // Another release replaces it whole.
        store(&staged, b"{\"m\":2}", "ed25519 cc", b"ed25519 dd\n").unwrap();
        assert_eq!(load(&staged).unwrap().0, b"{\"m\":2}".to_vec());
        for missing in [MANIFEST, SIG, SIG2] {
            store(&staged, b"{\"m\":3}", "ed25519 ee", b"ed25519 ff\n").unwrap();
            std::fs::remove_file(staged.join(missing)).unwrap();
            assert_eq!(load(&staged), None, "{missing} missing: incomplete");
        }
    }

    /// Files already gone are forgotten; one that cannot be deleted is an error — the caller
    /// must not take the release for forgotten.
    #[test]
    fn a_file_that_cannot_be_deleted_is_an_error_and_one_not_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir_in(dir.path());
        remove(&staged).expect("nothing staged, nothing to forget");
        store(&staged, b"{\"m\":1}", "ed25519 aa", b"ed25519 bb\n").unwrap();
        remove(&staged).unwrap();
        assert_eq!(load(&staged), None);
        for stuck in [MANIFEST, SIG, SIG2] {
            // A folder in the file's place: `remove_file` fails on it, on every system.
            std::fs::create_dir(staged.join(stuck)).unwrap();
            assert!(remove(&staged).is_err(), "{stuck}");
            std::fs::remove_dir(staged.join(stuck)).unwrap();
        }
    }
}
