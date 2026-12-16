//! The bridge's CA certificate in ANOTHER program's PEM file of trusted roots (`--trust-file`):
//! added while the bridge runs, taken out again when it stops (the operator's ruling of
//! 2026-12-16). Without `--trust-file` no foreign file is touched; the tool knows no default
//! path and no other program's name.
//!
//! * **Add** ([`add`]): if a CERTIFICATE block of the file already holds the CA (the DER is
//!   compared, not the text) nothing is done. Otherwise the CA is appended as one more PEM block,
//!   in the file's own line breaks, keeping whether the file ends with a line break. Before the
//!   first change ever, an untouched copy is kept beside it (`<file>.orig-<yyyy-mm-dd>`) and
//!   its SHA-256 recorded in the bridge's closed state folder ([`crate::state`]): only that copy
//!   is ever named or compared with, and only while its bytes still match the record.
//! * **Remove** ([`remove`]): exactly the blocks holding the CA are taken out (with the line
//!   break that came with them — but text the owner typed after our END marker stays), nothing
//!   else. The result is compared with the recorded copy.
//! * A file that does not exist, is empty, has no certificate block, is UTF-16 or is a link is
//!   not created or "fixed": left as it is, and said so.
//! * Every change goes through [`crate::edit`]: guarded by an intent record, in place, checked
//!   before writing, read back and checked after (every block that parsed before still parses,
//!   byte-equal, the count +1 / −1), the previous bytes written back on any mismatch.

use std::fs;
use std::path::{Path, PathBuf};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;

use crate::certs::{CA_CERT, CA_COMMON_NAME};
use crate::edit::{self, Decision, Edited};
use crate::state::{self, CopyCheck, CopyRecord, State};

const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
const END: &[u8] = b"-----END CERTIFICATE-----";
/// The two answers that mean "nothing to do" (not a refusal).
pub const ALREADY_IN: &str = "the bridge's CA is already in it";
pub const NOT_IN: &str = "the bridge's CA is not in it";

/// One CERTIFICATE block of a PEM file: from its BEGIN line to the end of its END marker
/// (`marker_end`) and of the END line (`end`, line break not included), and its DER if it
/// parses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub start: usize,
    pub marker_end: usize,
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
                marker_end: bytes.len(),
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
        found.push(Block {
            start,
            marker_end: end_marker + END.len(),
            end,
            der,
        });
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
}

/// Which blocks are the bridge's.
#[derive(Debug, Clone)]
pub enum Ours {
    /// Its own CA, by DER — the normal case.
    Ca(Ca),
    /// Any CA a tls-bridge makes, by the name every one of them carries — only for taking out,
    /// when the bridge's own `bridge-ca.pem` cannot be read (a start that failed).
    AnyBridgeCa,
}

impl Ours {
    pub fn matches(&self, der: &[u8]) -> bool {
        match self {
            Ours::Ca(ca) => der == ca.der.as_slice(),
            Ours::AnyBridgeCa => der
                .windows(CA_COMMON_NAME.len())
                .any(|w| w == CA_COMMON_NAME.as_bytes()),
        }
    }

    fn is(&self, block: &Block) -> bool {
        block.der.as_deref().is_some_and(|der| self.matches(der))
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
    if found
        .iter()
        .any(|block| block.der.as_deref() == Some(ca.der.as_slice()))
    {
        return Decision::Leave(ALREADY_IN.to_owned());
    }
    let eol = edit::line_ending(bytes, b"\n");
    edit::append(bytes, &ca.block(eol), eol)
}

/// The decision to take the CA out again (pure): every block holding it, with its line break —
/// or, when the owner typed something after our END marker on that line, up to the marker only
/// (their text stays).
pub fn plan_remove(bytes: &[u8], ours: &Ours) -> Decision {
    let spans: Vec<(usize, usize)> = blocks(bytes)
        .iter()
        .filter(|block| ours.is(block))
        .map(|block| {
            let after_marker = &bytes[block.marker_end..block.end];
            if after_marker.iter().all(u8::is_ascii_whitespace) {
                edit::whole_line_span(bytes, block.start, block.end)
            } else {
                (block.start, block.marker_end)
            }
        })
        .collect();
    if spans.is_empty() {
        return Decision::Leave(NOT_IN.to_owned());
    }
    edit::cut(bytes, &spans)
}

/// The check of a content after adding: the blocks of `before`, in order, byte-equal, then the
/// CA once more.
fn check_added(before: &[u8], ca: &Ca, after: &[u8]) -> Result<(), String> {
    let mut expected = contents(before);
    expected.push(Some(ca.der.clone()));
    compare(&expected, &contents(after))
}

/// The check of a content after removing: the blocks of `before` without ours, in order,
/// byte-equal.
fn check_removed(before: &[u8], ours: &Ours, after: &[u8]) -> Result<(), String> {
    let expected: Vec<Option<Vec<u8>>> = contents(before)
        .into_iter()
        .filter(|der| !der.as_deref().is_some_and(|der| ours.matches(der)))
        .collect();
    compare(&expected, &contents(after))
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

/// The untouched copy of `file` the bridge made (its path), making it now from `bytes` if none
/// was made yet: `<file>.orig-<yyyy-mm-dd>` (a free name: `-2`, `-3`… when taken — an existing
/// file is never overwritten, never adopted), its SHA-256 recorded in `state`.
pub fn make_copy(file: &Path, bytes: &[u8], state: &State) -> Result<PathBuf, String> {
    if let (Some(record), _) = state.check_copy(file) {
        return Ok(record.copy);
    }
    let name = file
        .file_name()
        .ok_or_else(|| format!("{}: no file name", file.display()))?;
    let date = &crate::clock::utc_now()[..10];
    let mut last_error = String::new();
    for n in 1..100 {
        let mut copy_name = name.to_os_string();
        copy_name.push(if n == 1 {
            format!(".orig-{date}")
        } else {
            format!(".orig-{date}-{n}")
        });
        let copy = file.with_file_name(copy_name);
        let made = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&copy)
            .and_then(|mut out| {
                use std::io::Write;
                out.write_all(bytes).and_then(|()| out.sync_all())
            });
        match made {
            Ok(()) => {
                state.write_copy(&CopyRecord {
                    of: file.to_path_buf(),
                    copy: copy.clone(),
                    sha256: state::hex(&state::sha256(bytes)),
                    made: crate::clock::utc_now(),
                })?;
                return Ok(copy);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                last_error = format!("{}: {e}", copy.display());
                break;
            }
        }
    }
    Err(format!("cannot make the untouched copy: {last_error}"))
}

/// The untouched copy, made now from the file as it is (`service install`, as an administrator:
/// the service account may not create files in the other program's folder).
pub fn keep_first_copy(file: &Path, state: &State) -> Result<PathBuf, String> {
    let bytes = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    make_copy(file, &bytes, state)
}

/// Adds the CA to `file` (see the module).
pub fn add(file: &Path, ca: &Ca, state: &State) -> Edited {
    edit::edit(
        file,
        &state.trust_slot(),
        |bytes| plan_add(bytes, ca),
        |before, after| check_added(before, ca, after),
        |before| {
            make_copy(file, before, state).err().map(|why| {
                format!("no untouched copy could be kept ({why}); the CA was added anyway")
            })
        },
    )
}

/// Takes the CA out of `file` again (see the module).
pub fn remove(file: &Path, ours: &Ours, state: &State) -> Edited {
    edit::edit(
        file,
        &state.trust_slot(),
        |bytes| plan_remove(bytes, ours),
        |before, after| check_removed(before, ours, after),
        |_| None,
    )
}

/// The recorded untouched copy, for a message: which, how old, whether its bytes still match.
pub fn copy_text(file: &Path, state: &State) -> String {
    match state.check_copy(file) {
        (None, _) => "no untouched copy was recorded by the bridge".to_owned(),
        (Some(record), CopyCheck::Good(_)) => format!(
            "the untouched copy {} (made by the bridge {}, as old as the install; its bytes as \
             made)",
            record.copy.display(),
            record.made
        ),
        (Some(record), CopyCheck::Changed(why)) => format!(
            "the untouched copy {} (made by the bridge {}): {why} - do NOT put it back",
            record.copy.display(),
            record.made
        ),
        (Some(record), CopyCheck::None) => record.copy.display().to_string(),
    }
}

/// After a removal: is `file` byte-identical to the untouched copy the bridge made? For the
/// journal.
pub fn against_copy(file: &Path, now: &[u8], state: &State) -> String {
    match state.check_copy(file) {
        (Some(record), CopyCheck::Good(bytes)) if bytes == now => format!(
            "byte-identical to the untouched copy {} (made by the bridge {})",
            record.copy.display(),
            record.made
        ),
        (Some(record), CopyCheck::Good(_)) => format!(
            "not identical to the untouched copy {} made by the bridge {} (the file changed \
             since; only the bridge's block was taken out)",
            record.copy.display(),
            record.made
        ),
        _ => format!("not compared: {}", copy_text(file, state)),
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
        ours: Ours,
        state: State,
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
        Setup {
            dir,
            ours: Ours::Ca(ca.clone()),
            ca,
            state: State::of_bridge(&bridge),
            others,
        }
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

    /// Add, add again, remove, remove again: the file byte-identical at the end, the recorded
    /// copy the original, one copy only.
    fn round_trip(s: &Setup, name: &str, original: &[u8]) {
        let path = write(&s.dir, name, original);
        let added = add(&path, &s.ca, &s.state);
        assert!(changed(&added), "{name}: {added:?}");
        let now = fs::read(&path).unwrap();
        assert!(
            now.starts_with(original),
            "{name}: the original bytes were touched"
        );
        assert_eq!(
            now.ends_with(b"\n") || now.ends_with(b"\r"),
            original.ends_with(b"\n") || original.ends_with(b"\r"),
            "{name}: final line break"
        );
        let mut expected = contents(original);
        expected.push(Some(s.ca.der.clone()));
        assert_eq!(contents(&now), expected, "{name}");
        let (record, check) = s.state.check_copy(&path);
        assert_eq!(check, CopyCheck::Good(original.to_vec()), "{name}");
        assert_eq!(left(&add(&path, &s.ca, &s.state)), ALREADY_IN);
        assert_eq!(fs::read(&path).unwrap(), now, "{name}");
        assert!(changed(&remove(&path, &s.ours, &s.state)), "{name}");
        assert_eq!(
            fs::read(&path).unwrap(),
            original,
            "{name}: not byte-identical"
        );
        assert!(
            against_copy(&path, original, &s.state).starts_with("byte-identical"),
            "{name}"
        );
        assert_eq!(left(&remove(&path, &s.ours, &s.state)), NOT_IN);
        assert_eq!(
            s.state.check_copy(&path).0,
            record,
            "{name}: another copy recorded"
        );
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
            (b"\r", false, true),
            (b"\r", true, false),
        ]
        .into_iter()
        .enumerate()
        {
            let original = bundle(&s.others, eol, junk, final_break);
            round_trip(&s, &format!("roots-{n}.pem"), &original);
            // Our block is written in the file's own line breaks.
            let path = s.dir.path().join(format!("roots-{n}.pem"));
            assert!(changed(&add(&path, &s.ca, &s.state)));
            let now = fs::read(&path).unwrap();
            let tail = &now[original.len()..];
            let lf = tail.iter().filter(|&&b| b == b'\n').count();
            let cr = tail.iter().filter(|&&b| b == b'\r').count();
            match eol {
                b"\n" => assert_eq!(cr, 0, "{n}: CR in an LF file"),
                b"\r" => assert_eq!(lf, 0, "{n}: LF in a CR file"),
                _ => assert_eq!(lf, cr, "{n}: not CRLF"),
            }
            assert!(changed(&remove(&path, &s.ours, &s.state)));
        }
    }

    /// The reviewer's gaps: a byte-order mark, mixed line breaks, blank lines after the last
    /// block.
    #[test]
    fn a_bom_mixed_line_breaks_and_blank_lines_survive_the_round_trip() {
        let s = setup("trust-oddities");
        let mut bom = b"\xEF\xBB\xBF".to_vec();
        bom.extend_from_slice(&bundle(&s.others, b"\r\n", false, true));
        round_trip(&s, "bom.pem", &bom);
        let mut mixed = bundle(&s.others[..1], b"\n", false, true);
        mixed.extend_from_slice(&bundle(&s.others[1..], b"\r\n", false, true));
        round_trip(&s, "mixed.pem", &mixed);
        let mut blank = bundle(&s.others, b"\n", false, true);
        blank.extend_from_slice(b"\n\n\n");
        round_trip(&s, "blank.pem", &blank);
    }

    /// The owner appended after our block (CRLF, no final newline): only our block goes, the
    /// file is what it would have been without us.
    #[test]
    fn a_block_added_by_someone_else_meanwhile_stays() {
        let s = setup("trust-meanwhile");
        for (eol, final_break) in [(&b"\n"[..], true), (b"\r\n", false)] {
            let original = bundle(&s.others[..1], eol, false, final_break);
            let name = format!("roots-{}.pem", eol.len());
            let path = write(&s.dir, &name, &original);
            assert!(changed(&add(&path, &s.ca, &s.state)));
            // The other program's updater appends a root after ours.
            let theirs = bundle(&s.others[1..], eol, false, final_break);
            let mut grown = fs::read(&path).unwrap();
            if final_break {
                grown.extend_from_slice(&theirs);
            } else {
                grown.extend_from_slice(eol);
                grown.extend_from_slice(&theirs);
            }
            fs::write(&path, &grown).unwrap();
            assert!(changed(&remove(&path, &s.ours, &s.state)));
            let now = fs::read(&path).unwrap();
            let mut without_us = original.clone();
            if !final_break {
                without_us.extend_from_slice(eol);
            }
            without_us.extend_from_slice(&theirs);
            assert_eq!(now, without_us, "{name}");
            let said = against_copy(&path, &now, &s.state);
            assert!(said.starts_with("not identical"), "{said}");
        }
    }

    #[test]
    fn the_ca_is_found_by_its_der_not_its_text() {
        let s = setup("trust-der");
        // The CA written with CRLF in an LF file: still "already there", and taken out exactly.
        let original = bundle(&s.others[..1], b"\n", false, true);
        let mut text = original.clone();
        text.extend_from_slice(&s.ca.block(b"\r\n"));
        text.extend_from_slice(b"\r\n");
        let path = write(&s.dir, "roots.pem", &text);
        assert_eq!(left(&add(&path, &s.ca, &s.state)), ALREADY_IN);
        // Another certificate is not taken for it.
        let other = Ours::Ca(Ca::from_pem(&s.others[1]).unwrap());
        assert_eq!(left(&remove(&path, &other, &s.state)), NOT_IN);
        assert!(changed(&remove(&path, &s.ours, &s.state)));
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    /// F7: text the owner typed after our END marker stays.
    #[test]
    fn text_after_our_end_marker_is_kept() {
        let s = setup("trust-end-text");
        let original = bundle(&s.others[..1], b"\n", false, true);
        let mut text = original.clone();
        text.extend_from_slice(&s.ca.block(b"\n"));
        text.extend_from_slice(b"  # added by the shop\nlast line\n");
        let path = write(&s.dir, "roots.pem", &text);
        assert!(changed(&remove(&path, &s.ours, &s.state)));
        let mut expected = original;
        expected.extend_from_slice(b"  # added by the shop\nlast line\n");
        assert_eq!(fs::read(&path).unwrap(), expected);
    }

    /// F1: when the bridge's own CA cannot be read, any tls-bridge CA is found by the name all
    /// of them carry — and nothing else.
    #[test]
    fn any_bridge_ca_is_found_by_its_name() {
        let s = setup("trust-any");
        assert!(Ours::AnyBridgeCa.matches(&s.ca.der));
        for other in &s.others {
            let der = Ca::from_pem(other).unwrap().der;
            assert!(!Ours::AnyBridgeCa.matches(&der));
        }
        let original = bundle(&s.others, b"\n", false, true);
        let path = write(&s.dir, "roots.pem", &original);
        assert!(changed(&add(&path, &s.ca, &s.state)));
        assert!(changed(&remove(&path, &Ours::AnyBridgeCa, &s.state)));
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn a_file_that_is_not_a_bundle_is_left_as_it_is() {
        let s = setup("trust-refuse");
        let missing = s.dir.path().join("absent.pem");
        assert_eq!(
            left(&add(&missing, &s.ca, &s.state)),
            "does not exist: not created"
        );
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
            assert!(
                left(&add(&path, &s.ca, &s.state)).starts_with(why),
                "{name}"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes, "{name}");
            assert_eq!(s.state.check_copy(&path).0, None, "{name}: a copy was made");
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
        assert!(changed(&add(&path, &s.ca, &s.state)));
        assert!(changed(&remove(&path, &s.ours, &s.state)));
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn a_failure_after_the_write_puts_the_bytes_back() {
        let s = setup("trust-fault");
        let original = bundle(&s.others, b"\r\n", true, false);
        let path = write(&s.dir, "roots.pem", &original);
        // Between the write and the read-back the file loses its first block (a fault).
        let edited = edit::edit_with(
            &path,
            &s.state.trust_slot(),
            |bytes| plan_add(bytes, &s.ca),
            |before, after| check_added(before, &s.ca, after),
            |_| None,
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

    /// F5: the copy is made once, recorded with its SHA-256; a `<name>.orig-*` somebody else
    /// put there is never adopted; a recorded copy whose bytes changed is never offered.
    #[test]
    fn only_the_copy_the_bridge_made_is_ever_named() {
        let s = setup("trust-copy");
        let original = bundle(&s.others, b"\n", false, true);
        let path = write(&s.dir, "roots.pem", &original);
        let date = &crate::clock::utc_now()[..10];
        // Planted before the bridge ever ran: not adopted, not overwritten.
        let planted = s.dir.path().join(format!("roots.pem.orig-{date}"));
        fs::write(&planted, b"planted roots").unwrap();
        let copy = keep_first_copy(&path, &s.state).unwrap();
        assert_ne!(copy, planted);
        assert_eq!(fs::read(&planted).unwrap(), b"planted roots");
        assert_eq!(fs::read(&copy).unwrap(), original);
        fs::write(&path, b"changed").unwrap();
        assert_eq!(keep_first_copy(&path, &s.state).unwrap(), copy);
        assert_eq!(
            fs::read(&copy).unwrap(),
            original,
            "the copy was overwritten"
        );
        // The service's own add then makes no second one.
        fs::write(&path, &original).unwrap();
        assert!(changed(&add(&path, &s.ca, &s.state)));
        assert_eq!(s.state.check_copy(&path).0.unwrap().copy, copy);
        // Somebody writes into the copy: it is never offered to be put back.
        fs::write(&copy, b"planted roots").unwrap();
        let said = copy_text(&path, &s.state);
        assert!(said.contains("do NOT put it back"), "{said}");
        assert!(changed(&remove(&path, &s.ours, &s.state)));
        let said = against_copy(&path, &original, &s.state);
        assert!(
            said.starts_with("not compared") && said.contains("do NOT put it back"),
            "{said}"
        );
    }

    #[test]
    fn the_check_counts_and_compares_blocks() {
        let s = setup("trust-check");
        let original = bundle(&s.others, b"\n", false, true);
        let added = [original.clone(), s.ca.block(b"\n"), b"\n".to_vec()].concat();
        assert!(check_added(&original, &s.ca, &added).is_ok());
        assert!(check_added(&original, &s.ca, &original)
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
        assert!(check_added(&original, &s.ca, &swapped)
            .unwrap_err()
            .contains("block 1 is not as it was"));
        assert!(check_removed(&added, &s.ours, &original).is_ok());
        assert!(check_removed(&added, &s.ours, &added).is_err());
    }
}
