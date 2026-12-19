//! The HTTP agent, the capped reads and the download — moved unchanged from the gateway's
//! `update/fetch.rs`, which keeps `fetch_manifest`, `download` and `staged_package_path` as
//! names over these (and re-exports the rest at its old paths).
//!
//! Only an `https://` address is asked (plain `http://` in a test build only), and no redirect
//! is followed. The package is downloaded as `<final path>.part`, RESUMED after a break with an
//! HTTP `Range` request (a server that answers `200` instead of `206` sends the whole file
//! again, which is fine), after a free-space check. Only a package whose size and SHA-256 match
//! the signed manifest is renamed to its final path.
//!
//! Blocking (`ureq`): callers run these off their async runtime.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::files::{sync_dir_of, with_suffix};
use crate::release::{verify_package, PackageRefusal};

/// Free space kept beyond what the download itself needs.
pub const FREE_SPACE_MARGIN_BYTES: u64 = 64 * 1024 * 1024;

/// Why a request or a download did not get a verified package (the gateway maps each variant
/// to its own error of the same name).
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("{0}")]
    Refused(#[from] PackageRefusal),
    #[error("{url}: {reason}")]
    Http { url: String, reason: String },
    #[error("staging directory {path}: {reason}")]
    Io { path: PathBuf, reason: String },
    #[error("not enough free space in {path}: {needed} bytes needed, {available} available")]
    NoSpace {
        path: PathBuf,
        needed: u64,
        available: u64,
    },
    #[error("the download was cancelled (the service is stopping)")]
    Cancelled,
    #[error("another download of this package is running ({0})")]
    Busy(PathBuf),
}

/// One read from the source may wait this long; the download checks its cancel flag between
/// reads, so a stop waits at most about this long for it.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The whole of a manifest or signature request may take this long.
pub const MANIFEST_DEADLINE: Duration = Duration::from_secs(30);

/// The whole download of a package may take this long: a minute, plus the package at no less
/// than 32 KiB/s, at most two hours. A source that drips (or stalls) is cut off here — it
/// cannot hold a check, nor the graceful stop that waits for it, for longer.
pub fn download_deadline(package_size: u64) -> Duration {
    let secs = 60 + package_size / (32 * 1024);
    Duration::from_secs(secs.min(2 * 60 * 60))
}

/// Plain `http://` is accepted only in a test build; a shipped build asks `https://` only.
pub const PLAIN_HTTP_ALLOWED: bool = cfg!(any(test, feature = "test-support"));

/// Is `url` an address the update source may be asked at?
pub fn scheme_allowed(url: &str, plain_http_allowed: bool) -> bool {
    url.starts_with("https://") || (plain_http_allowed && url.starts_with("http://"))
}

/// An agent that follows no redirect (the source is exactly the configured address), with a
/// short timeout on every read (a stalled read is where a stop could otherwise wait — review
/// R2-3). The OVERALL deadline is checked by the callers between reads: ureq's own overall
/// `timeout` would replace the per-read timeout, so a stalled read would wait for the whole
/// deadline.
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(READ_TIMEOUT)
        .timeout_write(READ_TIMEOUT)
        .redirects(0)
        .build()
}

/// Read `reader` to its end (at most `cap + 1` bytes), the deadline checked between reads.
fn read_capped(
    reader: impl Read,
    cap: u64,
    deadline: std::time::Instant,
) -> std::io::Result<Vec<u8>> {
    let mut reader = reader.take(cap + 1);
    let mut body = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the answer took longer than its deadline",
            ));
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&buf[..n]);
    }
}

/// A failed request, as it is recorded, printed and logged: the address and the reason (which
/// may quote the address again) without any user name or password.
fn http_error(url: &str, reason: &str) -> FetchError {
    FetchError::Http {
        url: crate::address::shown_address(url),
        reason: crate::address::without_credentials(reason),
    }
}

/// The body of `url` (an answer `200`), at most `cap` bytes, within [`MANIFEST_DEADLINE`].
pub fn get_capped(url: &str, cap: u64) -> Result<Vec<u8>, FetchError> {
    let http = |reason: String| http_error(url, &reason);
    if !scheme_allowed(url, PLAIN_HTTP_ALLOWED) {
        return Err(http("only https:// addresses are asked".into()));
    }
    let deadline = std::time::Instant::now() + MANIFEST_DEADLINE;
    let resp = agent().get(url).call().map_err(|e| http(e.to_string()))?;
    if resp.status() != 200 {
        return Err(http(format!(
            "HTTP {} (redirects are not followed)",
            resp.status()
        )));
    }
    let body = read_capped(resp.into_reader(), cap, deadline).map_err(|e| http(e.to_string()))?;
    if body.len() as u64 > cap {
        return Err(http(format!("larger than {cap} bytes")));
    }
    Ok(body)
}

/// The answer to a request for a file that may not be there ([`get_capped_if_present`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaybeBody {
    /// The body (an answer `200`), at most the cap.
    Body(Vec<u8>),
    /// The source answered `404`: the file is not there.
    NotFound,
    /// The body is longer than the cap (only the cap and one byte more were read).
    LargerThanCap,
}

/// The body of `url`, at most `cap` bytes, within [`MANIFEST_DEADLINE`] — the same agent and
/// the same rules as [`get_capped`] — except that an answer `404` is "not there"
/// ([`MaybeBody::NotFound`]) and a body over the cap is said to be so
/// ([`MaybeBody::LargerThanCap`]) rather than failing the request. Any other failure (no
/// answer, a timeout, another status, a redirect — never followed) is an error.
pub fn get_capped_if_present(url: &str, cap: u64) -> Result<MaybeBody, FetchError> {
    let http = |reason: String| http_error(url, &reason);
    if !scheme_allowed(url, PLAIN_HTTP_ALLOWED) {
        return Err(http("only https:// addresses are asked".into()));
    }
    let deadline = std::time::Instant::now() + MANIFEST_DEADLINE;
    let resp = match agent().get(url).call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(404, _)) => return Ok(MaybeBody::NotFound),
        Err(e) => return Err(http(e.to_string())),
    };
    if resp.status() != 200 {
        return Err(http(format!(
            "HTTP {} (redirects are not followed)",
            resp.status()
        )));
    }
    let body = read_capped(resp.into_reader(), cap, deadline).map_err(|e| http(e.to_string()))?;
    if body.len() as u64 > cap {
        return Ok(MaybeBody::LargerThanCap);
    }
    Ok(MaybeBody::Body(body))
}

fn io_err(path: &Path, e: impl std::fmt::Display) -> FetchError {
    FetchError::Io {
        path: path.to_path_buf(),
        reason: e.to_string(),
    }
}

/// Bytes free for this process in `dir` (seam for tests: `space` below).
pub fn available_space(dir: &Path) -> std::io::Result<u64> {
    fs4::available_space(dir)
}

/// Download the package at `url` into `staging` as `final_path` (a file in `staging`),
/// resuming a `.part` left by an earlier try, and verify it against the size and SHA-256 its
/// signed manifest names. Returns the verified package's path. A package already there and
/// verified is not downloaded again.
#[allow(clippy::too_many_arguments)]
pub fn download(
    url: &str,
    staging: &Path,
    final_path: &Path,
    package_size: u64,
    package_sha256: [u8; 32],
    space: &dyn Fn(&Path) -> std::io::Result<u64>,
    deadline: Duration,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<PathBuf, FetchError> {
    if !scheme_allowed(url, PLAIN_HTTP_ALLOWED) {
        return Err(http_error(url, "only https:// addresses are asked"));
    }
    std::fs::create_dir_all(staging).map_err(|e| io_err(staging, e))?;
    let final_path = final_path.to_path_buf();
    if final_path.exists() {
        match verify_package(&final_path, package_size, package_sha256) {
            Ok(()) => return Ok(final_path),
            Err(_) => std::fs::remove_file(&final_path).map_err(|e| io_err(&final_path, e))?,
        }
    }
    let part = with_suffix(&final_path, ".part");
    // One download at a time per package file — across processes too (review R2-3): an OS
    // lock on `<part>.lock`, released when this function returns.
    let lock_path = with_suffix(&part, ".lock");
    let _one_at_a_time = {
        use fs4::fs_std::FileExt;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| io_err(&lock_path, e))?;
        if f.try_lock_exclusive().is_err() {
            return Err(FetchError::Busy(lock_path));
        }
        f
    };
    let mut have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if have > package_size {
        std::fs::remove_file(&part).map_err(|e| io_err(&part, e))?;
        have = 0;
    }
    let needed = package_size - have + FREE_SPACE_MARGIN_BYTES;
    let available = space(staging).map_err(|e| io_err(staging, e))?;
    if available < needed {
        return Err(FetchError::NoSpace {
            path: staging.to_path_buf(),
            needed,
            available,
        });
    }
    if have < package_size {
        let http = |reason: String| http_error(url, &reason);
        let ends_at = std::time::Instant::now() + deadline;
        let mut req = agent().get(url);
        if have > 0 {
            req = req.set("Range", &format!("bytes={have}-"));
        }
        let resp = req.call().map_err(|e| http(e.to_string()))?;
        if resp.status() != 200 && resp.status() != 206 {
            return Err(http(format!(
                "HTTP {} (redirects are not followed)",
                resp.status()
            )));
        }
        let resumed = resp.status() == 206 && have > 0;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(resumed)
            .write(true)
            .truncate(!resumed)
            .open(&part)
            .map_err(|e| io_err(&part, e))?;
        let start = if resumed { have } else { 0 };
        let mut reader = resp.into_reader().take(package_size - start);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            // A stop cancels between reads (review R2-3): what was written stays as `.part`
            // for the next try to resume.
            if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = file.sync_all();
                return Err(FetchError::Cancelled);
            }
            if std::time::Instant::now() >= ends_at {
                let _ = file.sync_all();
                return Err(http(format!(
                    "the download took longer than its deadline ({} s); it resumes at the next \
                     check",
                    deadline.as_secs()
                )));
            }
            let n = reader.read(&mut buf).map_err(|e| http(e.to_string()))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|e| io_err(&part, e))?;
        }
        file.sync_all().map_err(|e| io_err(&part, e))?;
    }
    match verify_package(&part, package_size, package_sha256) {
        Ok(()) => {}
        // A short file stays for the next try to resume; a wrong one is thrown away.
        Err(PackageRefusal::SizeMismatch { actual, expected }) if actual < expected => {
            return Err(http_error(
                url,
                &format!("the download stopped at {actual} of {expected} bytes"),
            ))
        }
        Err(refusal) => {
            let _ = std::fs::remove_file(&part);
            return Err(FetchError::Refused(refusal));
        }
    }
    std::fs::rename(&part, &final_path).map_err(|e| io_err(&final_path, e))?;
    sync_dir_of(&final_path);
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deadline, exactly: a minute, plus one second per whole 32 KiB, at most two hours.
    #[test]
    fn the_download_deadline_is_a_minute_plus_a_second_per_32_kib_at_most_two_hours() {
        const KIB32: u64 = 32 * 1024;
        let secs = |s: u64| Duration::from_secs(s);
        assert_eq!(download_deadline(KIB32 - 1), secs(60));
        assert_eq!(download_deadline(KIB32), secs(61));
        assert_eq!(download_deadline(KIB32 * 600), secs(660));
        assert_eq!(download_deadline(KIB32 * (2 * 60 * 60 - 61)), secs(7199));
        assert_eq!(download_deadline(KIB32 * (2 * 60 * 60 - 60)), secs(7200));
        assert_eq!(download_deadline(KIB32 * (2 * 60 * 60)), secs(7200));
    }

    #[test]
    fn a_shipped_build_asks_https_only_and_follows_no_redirect() {
        assert!(scheme_allowed("https://u.example/m.json", false));
        assert!(!scheme_allowed("http://u.example/m.json", false));
        assert!(!scheme_allowed("ftp://u.example/m.json", true));
        assert!(scheme_allowed("http://127.0.0.1/m.json", true));
        // This test build may use plain http (local stub servers); a shipped one may not.
        const { assert!(PLAIN_HTTP_ALLOWED) };
    }
}
