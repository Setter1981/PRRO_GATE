//! The bridge's CA certificate in ANOTHER program's PEM file of trusted roots (`--trust-file`):
//! added while the bridge runs, taken out again when it stops (the operator's ruling of
//! 2026-12-16). Without `--trust-file` no foreign file is touched; the tool knows no default
//! path and no other program's name.
//!
//! * **Add** ([`add`]): if a CERTIFICATE block of the file already holds the CA (the DER is
//!   compared, not the text) nothing is done. Otherwise an untouched copy is kept beside it the
//!   first time only (`<file>.orig-<yyyy-mm-dd>`, never made again once one exists), and the CA
//!   is appended as one more PEM block, in the file's own line breaks, keeping whether the file
//!   ends with a line break.
//! * **Remove** ([`remove`]): exactly the blocks holding the CA are taken out (with the line
//!   break that came with them), nothing else. The result is compared with the untouched copy
//!   and the journal says whether it is byte-identical (if the file changed meanwhile it is
//!   not, and that is fine: only our block went).
//! * A file that does not exist, is empty, has no certificate block, or is UTF-16 is not
//!   created or "fixed": left as it is, and said so.
//! * Every change goes through [`crate::edit`]: in place, checked before writing, read back and
//!   checked after (every block that parsed before still parses, byte-equal, the count +1 / −1),
//!   the previous bytes written back on any mismatch.

use std::fs;
use std::path::{Path, PathBuf};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;

use crate::certs::CA_CERT;
use crate::edit::{self, Decision, Edited};

const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
const END: &[u8] = b"-----END CERTIFICATE-----";
/// The two answers that mean "nothing to do" (not a refusal).
pub const ALREADY_IN: &str = "the bridge's CA is already in it";
pub const NOT_IN: &str = "the bridge's CA is not in it";

/// One CERTIFICATE block of a PEM file: from its BEGIN line to the end of its END line (line
/// break not included), and its DER if it parses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub start: usize,
    pub end: usize,
    pub der: Option<Vec<u8>>,
}

fn at_line_start(bytes: &[u8], at: usize) -> bool {
    at == 0 || matches!(bytes[at - 1], b'\n' | b'\r')
}

fn find(bytes: &[u8], from: usize, marker: &[u8]) -> Option<usize> {
    let mut at = from;
    while at + marker.len() <= bytes.len() {
        let found = bytes[at..]
            .windows(marker.len())
            .position(|w| w == marker)?
            + at;
        if at_line_start(bytes, found) {
            return Some(found);
        }
        at = found + 1;
    }
    None
}

/// The CERTIFICATE blocks, in order. A BEGIN without an END is one last block that does not
/// parse.
pub fn blocks(bytes: &[u8]) -> Vec<Block> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(start) = find(bytes, at, BEGIN) {
        let Some(end_marker) = find(bytes, start + BEGIN.len(), END) else {
            found.push(Block {
                start,
                end: bytes.len(),
                der: None,
            });
            break;
        };
        // The END line runs to its line break.
        let end = bytes[end_marker..]
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')
            .map_or(bytes.len(), |n| end_marker + n);
        let der = CertificateDer::from_pem_slice(&bytes[start..end])
            .ok()
            .map(|der| der.to_vec());
        found.push(Block { start, end, der });
        at = end;
    }
    found
}

/// What the blocks hold, in order (`None`: a block that does not parse).
pub fn contents(bytes: &[u8]) -> Vec<Option<Vec<u8>>> {
    blocks(bytes).into_iter().map(|block| block.der).collect()
}

/// The bridge's CA certificate: its DER and its PEM lines (BEGIN, base64, END) as `init`
/// wrote them, to be joined with the target file's own line breaks.
#[derive(Debug, Clone)]
pub struct Ca {
    pub der: Vec<u8>,
    lines: Vec<Vec<u8>>,
}

impl Ca {
    /// `bridge-ca.pem` from the bridge's folder.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(CA_CERT);
        let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_pem(&bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn from_pem(bytes: &[u8]) -> Result<Self, String> {
        let first = blocks(bytes)
            .into_iter()
            .next()
            .ok_or("no certificate in it")?;
        let der = first.der.ok_or("its certificate does not parse")?;
        let lines: Vec<Vec<u8>> = bytes[first.start..first.end]
            .split(|&b| b == b'\n' || b == b'\r')
            .map(|line| line.trim_ascii_end().to_vec())
            .filter(|line| !line.is_empty())
            .collect();
        let ca = Self { der, lines };
        // The block as it will be written must hold exactly this certificate.
        if contents(&ca.block(b"\n")) != [Some(ca.der.clone())] {
            return Err("its certificate block cannot be re-written".to_owned());
        }
        Ok(ca)
    }

    /// The PEM block, lines joined by `eol`, no line break after the END line.
    pub fn block(&self, eol: &[u8]) -> Vec<u8> {
        self.lines.join(eol)
    }

    fn is(&self, block: &Block) -> bool {
        block.der.as_deref() == Some(self.der.as_slice())
    }
}

/// Why a file is not touched at all (nothing to add to), or `None`.
fn not_a_bundle(bytes: &[u8], found: &[Block]) -> Option<String> {
    if bytes.is_empty() {
        Some("it is empty: not touched".to_owned())
    } else if edit::is_utf16(bytes) {
        Some("it is UTF-16: not touched".to_owned())
    } else if found.is_empty() {
        Some("it has no certificate block: not a PEM file of trusted roots, not touched".to_owned())
    } else {
        None
    }
}

/// The decision to add the CA (pure).
pub fn plan_add(bytes: &[u8], ca: &Ca) -> Decision {
    let found = blocks(bytes);
    if let Some(why) = not_a_bundle(bytes, &found) {
        return Decision::Leave(why);
    }
    if found.iter().any(|block| ca.is(block)) {
        return Decision::Leave(ALREADY_IN.to_owned());
    }
    let eol = edit::line_ending(bytes, b"\n");
    edit::append(bytes, &ca.block(eol), eol)
}

/// The decision to take the CA out again (pure): every block holding it, with its line break.
pub fn plan_remove(bytes: &[u8], ca: &Ca) -> Decision {
    let spans: Vec<(usize, usize)> = blocks(bytes)
        .iter()
        .filter(|block| ca.is(block))
        .map(|block| edit::whole_line_span(bytes, block.start, block.end))
        .collect();
    if spans.is_empty() {
        return Decision::Leave(NOT_IN.to_owned());
    }
    edit::cut(bytes, &spans)
}

/// The check of a content after adding: the blocks of `before`, in order, byte-equal, then the
/// CA once more.
fn check_added(before: &[u8], ca: &Ca) -> impl Fn(&[u8]) -> Result<(), String> {
    let mut expected = contents(before);
    expected.push(Some(ca.der.clone()));
    move |after| compare(&expected, &contents(after))
}

/// The check of a content after removing: the blocks of `before` without the CA's, in order,
/// byte-equal.
fn check_removed(before: &[u8], ca: &Ca) -> impl Fn(&[u8]) -> Result<(), String> {
    let expected: Vec<Option<Vec<u8>>> = contents(before)
        .into_iter()
        .filter(|der| der.as_deref() != Some(ca.der.as_slice()))
        .collect();
    move |after| compare(&expected, &contents(after))
}

fn compare(expected: &[Option<Vec<u8>>], found: &[Option<Vec<u8>>]) -> Result<(), String> {
    if expected.len() != found.len() {
        return Err(format!(
            "{} certificate block(s) expected, {} found",
            expected.len(),
            found.len()
        ));
    }
    match expected.iter().zip(found).position(|(a, b)| a != b) {
        Some(n) => Err(format!("certificate block {} is not as it was", n + 1)),
        None => Ok(()),
    }
}

/// The untouched copies kept beside `file` so far (`<name>.orig-*`), sorted.
pub fn copies(file: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
        return Vec::new();
    };
    let prefix = format!("{}.orig-", name.to_string_lossy());
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

/// Where the first untouched copy goes: `<file>.orig-<yyyy-mm-dd>` (UTC date), or `None` when
/// one is already there.
fn first_copy(file: &Path) -> Option<PathBuf> {
    if !copies(file).is_empty() {
        return None;
    }
    let date = &crate::clock::utc_now()[..10];
    let mut name = file.file_name()?.to_os_string();
    name.push(format!(".orig-{date}"));
    Some(file.with_file_name(name))
}

/// The first untouched copy of `file`, made now from its current bytes if there is none yet
/// (`service install` does this as an administrator: the service account may not create files
/// in the other program's folder).
pub fn keep_first_copy(file: &Path) -> Result<PathBuf, String> {
    if let Some(existing) = copies(file).into_iter().next() {
        return Ok(existing);
    }
    let copy = first_copy(file).ok_or_else(|| format!("{}: no file name", file.display()))?;
    let bytes = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&copy)
        .and_then(|mut out| {
            use std::io::Write;
            out.write_all(&bytes).and_then(|()| out.sync_all())
        })
        .map_err(|e| format!("{}: cannot make the untouched copy: {e}", copy.display()))?;
    Ok(copy)
}

/// Adds the CA to `file` (see the module).
pub fn add(file: &Path, ca: &Ca) -> Edited {
    let decided = std::cell::RefCell::new(Vec::new());
    let copy = first_copy(file);
    // The check is built from the bytes the editor read, under its lock.
    let check = |content: &[u8]| {
        let before = decided.borrow();
        check_added(&before, ca)(content)
    };
    edit::edit(
        file,
        |bytes| {
            decided.borrow_mut().extend_from_slice(bytes);
            plan_add(bytes, ca)
        },
        check,
        copy.as_deref(),
    )
}

/// Takes the CA out of `file` again (see the module).
pub fn remove(file: &Path, ca: &Ca) -> Edited {
    let decided = std::cell::RefCell::new(Vec::new());
    let check = |content: &[u8]| {
        let before = decided.borrow();
        check_removed(&before, ca)(content)
    };
    edit::edit(
        file,
        |bytes| {
            decided.borrow_mut().extend_from_slice(bytes);
            plan_remove(bytes, ca)
        },
        check,
        None,
    )
}

/// After a removal: is `file` byte-identical to its first untouched copy? For the journal.
pub fn against_copy(file: &Path, now: &[u8]) -> String {
    match copies(file).into_iter().next() {
        None => "no untouched copy to compare with".to_owned(),
        Some(copy) => match fs::read(&copy) {
            Ok(bytes) if bytes == now => {
                format!("byte-identical to the untouched copy {}", copy.display())
            }
            Ok(_) => format!(
                "not identical to the untouched copy {} (the file changed meanwhile; only the \
                 bridge's block was taken out)",
                copy.display()
            ),
            Err(e) => format!("the untouched copy {} cannot be read ({e})", copy.display()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::certs;
    use crate::edit::{Failure, Outcome};
    use crate::tests::{TempDir, TestCa};

    fn pem_of(ca: &TestCa) -> Vec<u8> {
        ca.pem().into_bytes()
    }

    /// A bundle of `roots` (PEM texts) joined by `eol`, with `junk` between them, ending with a
    /// line break or not.
    fn bundle(roots: &[Vec<u8>], eol: &[u8], junk: bool, final_break: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if junk {
            out.extend_from_slice(b"# Trusted roots of a program");
            out.extend_from_slice(eol);
        }
        for (n, root) in roots.iter().enumerate() {
            let lines: Vec<&[u8]> = root
                .split(|&b| b == b'\n' || b == b'\r')
                .filter(|l| !l.is_empty())
                .collect();
            out.extend_from_slice(&lines.join(eol));
            out.extend_from_slice(eol);
            if junk && n == 0 {
                out.extend_from_slice(b"Subject: some other CA (text between blocks)");
                out.extend_from_slice(eol);
                out.extend_from_slice(eol);
            }
        }
        if !final_break {
            out.truncate(out.len() - eol.len());
        }
        out
    }

    struct Setup {
        dir: TempDir,
        ca: Ca,
        others: Vec<Vec<u8>>,
    }

    fn setup(tag: &str) -> Setup {
        let dir = TempDir::new(tag);
        let bridge = dir.path().join("bridge");
        certs::init(&bridge).unwrap();
        let ca = Ca::load(&bridge).unwrap();
        let others = vec![
            pem_of(&TestCa::new("root one")),
            pem_of(&TestCa::new("root two")),
        ];
        Setup { dir, ca, others }
    }

    fn write(dir: &TempDir, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn changed(edited: &Edited) -> bool {
        matches!(edited.result, Ok(Outcome::Changed { .. }))
    }

    fn left(edited: &Edited) -> String {
        match &edited.result {
            Ok(Outcome::Left(why)) => why.clone(),
            other => panic!("not left alone: {other:?}"),
        }
    }

    #[test]
    fn added_with_the_files_own_line_breaks_and_removed_byte_identical() {
        let s = setup("trust-roundtrip");
        for (n, (eol, junk, final_break)) in [
            (&b"\n"[..], false, true),
            (b"\r\n", false, true),
            (b"\n", false, false),
            (b"\r\n", false, false),
            (b"\n", true, true),
            (b"\r\n", true, false),
        ]
        .into_iter()
        .enumerate()
        {
            let original = bundle(&s.others, eol, junk, final_break);
            let path = write(&s.dir, &format!("roots-{n}.pem"), &original);
            let added = add(&path, &s.ca);
            assert!(changed(&added), "{n}: {added:?}");
            let now = fs::read(&path).unwrap();
            assert!(
                now.starts_with(&original),
                "{n}: the original bytes were touched"
            );
            assert_eq!(now.ends_with(b"\n"), final_break, "{n}: final line break");
            let tail = &now[original.len()..];
            let other_break: &[u8] = if eol == b"\n" { b"\r\n" } else { b"\n" };
            if eol == b"\n" {
                assert!(
                    !tail.windows(2).any(|w| w == b"\r\n"),
                    "{n}: CRLF in an LF file"
                );
            } else {
                let lf_only = tail
                    .iter()
                    .enumerate()
                    .any(|(i, &b)| b == b'\n' && (i == 0 || tail[i - 1] != b'\r'));
                assert!(!lf_only, "{n}: a bare LF in a CRLF file {other_break:?}");
            }
            let mut expected = contents(&original);
            expected.push(Some(s.ca.der.clone()));
            assert_eq!(contents(&now), expected, "{n}");
            // The untouched copy, once.
            let kept = copies(&path);
            assert_eq!(kept.len(), 1, "{n}");
            assert_eq!(fs::read(&kept[0]).unwrap(), original, "{n}");

            // A second add changes nothing.
            assert_eq!(left(&add(&path, &s.ca)), "the bridge's CA is already in it");
            assert_eq!(fs::read(&path).unwrap(), now, "{n}");

            let removed = remove(&path, &s.ca);
            assert!(changed(&removed), "{n}: {removed:?}");
            assert_eq!(
                fs::read(&path).unwrap(),
                original,
                "{n}: not byte-identical"
            );
            assert!(against_copy(&path, &original).starts_with("byte-identical"));
            assert_eq!(left(&remove(&path, &s.ca)), "the bridge's CA is not in it");
            assert_eq!(copies(&path).len(), 1, "{n}: a second copy was made");
        }
    }

    #[test]
    fn a_block_added_by_someone_else_meanwhile_stays() {
        let s = setup("trust-meanwhile");
        let original = bundle(&s.others[..1], b"\n", false, true);
        let path = write(&s.dir, "roots.pem", &original);
        assert!(changed(&add(&path, &s.ca)));
        // The other program's updater appends a root after ours.
        let mut grown = fs::read(&path).unwrap();
        grown.extend_from_slice(&bundle(&s.others[1..], b"\n", false, true));
        fs::write(&path, &grown).unwrap();
        assert!(changed(&remove(&path, &s.ca)));
        let now = fs::read(&path).unwrap();
        assert_eq!(now, bundle(&s.others, b"\n", false, true));
        assert!(
            against_copy(&path, &now).starts_with("not identical"),
            "{}",
            against_copy(&path, &now)
        );
    }

    #[test]
    fn the_ca_is_found_by_its_der_not_its_text() {
        let s = setup("trust-der");
        // The CA written with CRLF and the other root before it: still "already there".
        let mut text = bundle(&s.others[..1], b"\n", false, true);
        text.extend_from_slice(&s.ca.block(b"\r\n"));
        text.extend_from_slice(b"\r\n");
        let path = write(&s.dir, "roots.pem", &text);
        assert_eq!(left(&add(&path, &s.ca)), "the bridge's CA is already in it");
        // Another certificate is not taken for it.
        let other = Ca::from_pem(&s.others[1]).unwrap();
        assert_eq!(left(&remove(&path, &other)), "the bridge's CA is not in it");
    }

    #[test]
    fn a_file_that_is_not_a_bundle_is_left_as_it_is() {
        let s = setup("trust-refuse");
        let missing = s.dir.path().join("absent.pem");
        assert_eq!(left(&add(&missing, &s.ca)), "does not exist: not created");
        assert!(!missing.exists());
        for (name, bytes, why) in [
            ("empty.pem", &b""[..], "it is empty"),
            (
                "text.pem",
                b"just some text\n",
                "it has no certificate block",
            ),
            ("utf16.pem", b"\xFF\xFE-\x00-\x00", "it is UTF-16"),
        ] {
            let path = write(&s.dir, name, bytes);
            assert!(left(&add(&path, &s.ca)).starts_with(why), "{name}");
            assert_eq!(fs::read(&path).unwrap(), bytes, "{name}");
            assert!(copies(&path).is_empty(), "{name}: a copy was made");
        }
    }

    #[test]
    fn a_broken_block_already_there_is_kept_byte_for_byte() {
        let s = setup("trust-broken");
        let mut original = bundle(&s.others[..1], b"\n", false, true);
        original.extend_from_slice(
            b"-----BEGIN CERTIFICATE-----\nnot base64 !!\n-----END CERTIFICATE-----\n",
        );
        let path = write(&s.dir, "roots.pem", &original);
        assert_eq!(contents(&original).len(), 2);
        assert_eq!(contents(&original)[1], None);
        assert!(changed(&add(&path, &s.ca)));
        assert!(changed(&remove(&path, &s.ca)));
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn a_failure_after_the_write_puts_the_bytes_back() {
        let s = setup("trust-fault");
        let original = bundle(&s.others, b"\r\n", true, false);
        let path = write(&s.dir, "roots.pem", &original);
        let decided = std::cell::RefCell::new(Vec::new());
        let check = |content: &[u8]| check_added(&decided.borrow(), &s.ca)(content);
        // Between the write and the read-back the file loses its first block (a fault).
        let edited = edit::edit_with(
            &path,
            |bytes| {
                decided.borrow_mut().extend_from_slice(bytes);
                plan_add(bytes, &s.ca)
            },
            check,
            None,
            |file| {
                use std::io::{Seek, SeekFrom, Write};
                file.seek(SeekFrom::Start(40))?;
                file.write_all(b"!!!!")
            },
        );
        assert!(
            matches!(&edited.result, Err(Failure::Restored(_))),
            "{:?}",
            edited.result
        );
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn the_first_copy_is_made_once_from_the_file_as_it_is() {
        let s = setup("trust-first-copy");
        let original = bundle(&s.others, b"\n", false, true);
        let path = write(&s.dir, "roots.pem", &original);
        let copy = keep_first_copy(&path).unwrap();
        assert!(copy
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("roots.pem.orig-20"));
        assert_eq!(fs::read(&copy).unwrap(), original);
        fs::write(&path, b"changed").unwrap();
        assert_eq!(keep_first_copy(&path).unwrap(), copy);
        assert_eq!(
            fs::read(&copy).unwrap(),
            original,
            "the copy was overwritten"
        );
        // The service's own add then makes no second one.
        fs::write(&path, &original).unwrap();
        assert!(changed(&add(&path, &s.ca)));
        assert_eq!(copies(&path), [copy]);
    }

    #[test]
    fn the_check_counts_and_compares_blocks() {
        let s = setup("trust-check");
        let original = bundle(&s.others, b"\n", false, true);
        let added = [original.clone(), s.ca.block(b"\n"), b"\n".to_vec()].concat();
        assert!(check_added(&original, &s.ca)(&added).is_ok());
        assert!(check_added(&original, &s.ca)(&original)
            .unwrap_err()
            .contains("3 certificate block(s) expected, 2 found"));
        // A block that changed is found even if the count is right.
        let swapped = bundle(
            &[s.others[1].clone(), s.others[0].clone()],
            b"\n",
            false,
            true,
        );
        let swapped = [swapped, s.ca.block(b"\n")].concat();
        assert!(check_added(&original, &s.ca)(&swapped)
            .unwrap_err()
            .contains("block 1 is not as it was"));
        assert!(check_removed(&added, &s.ca)(&original).is_ok());
        assert!(check_removed(&added, &s.ca)(&added).is_err());
    }
}
