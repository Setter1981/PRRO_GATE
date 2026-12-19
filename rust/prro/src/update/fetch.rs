//! The update source and the download.
//!
//! Only the address `[updates] manifest_url` names is ever asked — there is no default, and
//! nothing here knows any other address. The manifest and its signature are small and capped;
//! the package is downloaded into the staging directory as `<name>.part`, RESUMED after a
//! break with an HTTP `Range` request (a server that answers `200` instead of `206` sends the
//! whole file again, which is fine), after a free-space check. Only a package whose size and
//! SHA-256 match the signed manifest is renamed to its final name ([`staged_package_path`]).
//!
//! Blocking (`ureq`): the update loop calls these through `spawn_blocking`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::manifest::{Refusal, Release};

// The HTTP agent (no redirects, a timeout on every read), the capped reads, the scheme rule
// and the download itself live in the shared release-trust crate (slice K1: one download for
// every program that installs a release) and are re-exported at their old paths;
// `fetch_manifest`, `download` and `staged_package_path` stay this program's names over them.
use prro_release_trust::get_capped;
pub use prro_release_trust::{
    available_space, download_deadline, scheme_allowed, FREE_SPACE_MARGIN_BYTES, MANIFEST_DEADLINE,
    PLAIN_HTTP_ALLOWED, READ_TIMEOUT,
};

/// Largest manifest accepted.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// Largest signature file accepted.
pub const MAX_SIGNATURE_BYTES: u64 = 1024;

/// Why a check or a download did not get a verified package.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("{0}")]
    Refused(#[from] Refusal),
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

/// The shared request's and download's error is this program's of the same name; a package
/// refusal becomes this program's [`Refusal`] of the same name.
impl From<prro_release_trust::FetchError> for FetchError {
    fn from(e: prro_release_trust::FetchError) -> Self {
        use prro_release_trust::FetchError as Shared;
        match e {
            Shared::Refused(refusal) => FetchError::Refused(refusal.into()),
            Shared::Http { url, reason } => FetchError::Http { url, reason },
            Shared::Io { path, reason } => FetchError::Io { path, reason },
            Shared::NoSpace {
                path,
                needed,
                available,
            } => FetchError::NoSpace {
                path,
                needed,
                available,
            },
            Shared::Cancelled => FetchError::Cancelled,
            Shared::Busy(lock_path) => FetchError::Busy(lock_path),
        }
    }
}

/// The manifest's bytes and its signature file's text: `<manifest_url>` and
/// `<manifest_url>.sig`.
pub fn fetch_manifest(manifest_url: &str) -> Result<(Vec<u8>, String), FetchError> {
    let manifest = get_capped(manifest_url, MAX_MANIFEST_BYTES)?;
    let sig_url = format!("{manifest_url}.sig");
    let sig = get_capped(&sig_url, MAX_SIGNATURE_BYTES)?;
    let sig =
        String::from_utf8(sig).map_err(|_| FetchError::Refused(Refusal::MalformedSignature))?;
    Ok((manifest, sig))
}

/// Largest second signature file accepted: the signature file format's own cap, 64 KiB
/// (design §15).
pub const MAX_SECOND_SIGNATURE_BYTES: u64 = prro_release_trust::MAX_SIGNATURE_FILE_BYTES as u64;

/// What the update source said when asked for the second signature file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecondSignatureFile {
    /// Its bytes (at most [`MAX_SECOND_SIGNATURE_BYTES`]).
    Found(Vec<u8>),
    /// The source has no such file (`404`).
    Missing,
    /// Longer than [`MAX_SECOND_SIGNATURE_BYTES`] (the rest was not read).
    TooLarge,
    /// It could not be fetched: why (no answer, a timeout, another status — the address
    /// named without credentials).
    Unfetchable(String),
}

/// The second signature file, `<manifest_url>.sig2` (design §12.2) — asked of the same
/// source, with the same agent and the same discipline as the manifest and its `.sig`. Every
/// outcome is an answer, never an error: it is judged (`second_signature::judge`), and only
/// "enough" lets the release be installed.
pub fn fetch_second_signature(manifest_url: &str) -> SecondSignatureFile {
    use prro_release_trust::MaybeBody;
    let url = format!("{manifest_url}.sig2");
    match prro_release_trust::get_capped_if_present(&url, MAX_SECOND_SIGNATURE_BYTES) {
        Ok(MaybeBody::Body(body)) => SecondSignatureFile::Found(body),
        Ok(MaybeBody::NotFound) => SecondSignatureFile::Missing,
        Ok(MaybeBody::LargerThanCap) => SecondSignatureFile::TooLarge,
        Err(e) => SecondSignatureFile::Unfetchable(e.to_string()),
    }
}

/// Where the package is: an absolute `http(s)://` address as it is, a bare name beside the
/// manifest.
pub fn package_url(manifest_url: &str, package_url: &str) -> String {
    if package_url.starts_with("http://") || package_url.starts_with("https://") {
        return package_url.to_string();
    }
    match manifest_url.rfind('/') {
        Some(i) => format!(
            "{}/{}",
            &manifest_url[..i],
            package_url.trim_start_matches('/')
        ),
        None => package_url.to_string(),
    }
}

/// The final name of a verified package of `release` in `staging`.
pub fn staged_package_path(staging: &Path, release: &Release) -> PathBuf {
    staging.join(format!("prro-{}.pkg", release.version))
}

/// Download `release`'s package from `url` into `staging`, resuming a `.part` left by an
/// earlier try, and verify it. Returns the verified package's path. A package already there
/// and verified is not downloaded again. (The shared download, with the release's final path,
/// size and SHA-256.)
pub fn download(
    url: &str,
    staging: &Path,
    release: &Release,
    space: &dyn Fn(&Path) -> std::io::Result<u64>,
    deadline: Duration,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<PathBuf, FetchError> {
    prro_release_trust::download(
        url,
        staging,
        &staged_package_path(staging, release),
        release.package_size,
        release.package_sha256,
        space,
        deadline,
        cancel,
    )
    .map_err(FetchError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::manifest::{Urgency, Version};
    use sha2::{Digest, Sha256};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn release_for(bytes: &[u8]) -> Release {
        Release {
            version: Version {
                major: 0,
                minor: 2,
                patch: 0,
            },
            urgency: Urgency::Normal,
            package_url: "pkg".into(),
            package_size: bytes.len() as u64,
            package_sha256: Sha256::digest(bytes).into(),
            min_from_version: None,
            issued_at: "x".into(),
            notes: String::new(),
            target: "t".into(),
        }
    }

    const T: Duration = Duration::from_secs(30);
    static NOT_CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Review R2-3: a stop cancels a download between reads — long before its deadline.
    #[test]
    fn a_download_is_cancelled_between_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut release = release_for(b"whatever");
        release.package_size = 100_000_000;
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        let got = download(
            &dripping_source(),
            dir.path(),
            &release,
            &plenty,
            // Long enough that only the cancel can end it this fast.
            Duration::from_secs(20),
            &cancel,
        );
        assert!(matches!(got, Err(FetchError::Cancelled)), "{got:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// Review R2-3: one download at a time per package file.
    #[test]
    fn a_second_download_of_the_same_package_is_refused() {
        use fs4::fs_std::FileExt;
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(b"whatever");
        let part =
            crate::update::state::with_suffix(&staged_package_path(dir.path(), &release), ".part");
        let lock =
            std::fs::File::create(crate::update::state::with_suffix(&part, ".lock")).unwrap();
        lock.try_lock_exclusive().unwrap();
        let got = download(
            "http://127.0.0.1:9/never",
            dir.path(),
            &release,
            &plenty,
            T,
            &NOT_CANCELLED,
        );
        assert!(matches!(got, Err(FetchError::Busy(_))), "{got:?}");
    }

    fn plenty(_: &Path) -> std::io::Result<u64> {
        Ok(u64::MAX / 2)
    }

    /// A source that answers the headers, then drips one byte every 300 ms, forever.
    fn dripping_source() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { return };
                std::thread::spawn(move || {
                    use std::io::Write;
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000000\r\n\r\n");
                    loop {
                        if s.write_all(b"x").is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(300));
                    }
                });
            }
        });
        format!("http://{addr}/pkg")
    }

    #[test]
    fn a_dripping_source_is_cut_off_at_the_overall_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let mut release = release_for(b"whatever");
        release.package_size = 100_000_000;
        let started = std::time::Instant::now();
        let got = download(
            &dripping_source(),
            dir.path(),
            &release,
            &plenty,
            Duration::from_secs(2),
            &NOT_CANCELLED,
        );
        assert!(matches!(got, Err(FetchError::Http { .. })), "{got:?}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "cut off at the deadline, not by the per-read timeout: {:?}",
            started.elapsed()
        );
        // The deadline scales with the package, within bounds.
        assert_eq!(download_deadline(0), Duration::from_secs(60));
        assert!(download_deadline(150 * 1024 * 1024) > Duration::from_secs(60 * 60));
        assert_eq!(
            download_deadline(u64::MAX / 2),
            Duration::from_secs(2 * 60 * 60)
        );
    }

    /// The caps are inclusive: a manifest or a signature of exactly the largest size is read,
    /// one byte more is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_manifest_or_signature_of_exactly_its_cap_is_read_one_byte_more_is_refused() {
        let server = MockServer::start().await;
        let manifest_cap = usize::try_from(MAX_MANIFEST_BYTES).unwrap();
        let signature_cap = usize::try_from(MAX_SIGNATURE_BYTES).unwrap();
        for (dir, manifest_len, signature_len) in [
            ("at-cap", manifest_cap, signature_cap),
            ("manifest-over", manifest_cap + 1, 10),
            ("signature-over", 10, signature_cap + 1),
        ] {
            Mock::given(method("GET"))
                .and(path(format!("/{dir}/manifest.json")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'm'; manifest_len]))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/{dir}/manifest.json.sig")))
                .respond_with(ResponseTemplate::new(200).set_body_string("s".repeat(signature_len)))
                .mount(&server)
                .await;
        }
        let fetch = |dir: &str| {
            let url = format!("{}/{dir}/manifest.json", server.uri());
            tokio::task::spawn_blocking(move || fetch_manifest(&url))
        };
        let (m, s) = fetch("at-cap").await.unwrap().unwrap();
        assert_eq!((m.len(), s.len()), (manifest_cap, signature_cap));
        let over = fetch("manifest-over").await.unwrap();
        assert!(
            matches!(&over, Err(FetchError::Http { url, reason })
                if url.ends_with("/manifest.json") && reason.contains("larger than 65536 bytes")),
            "{over:?}"
        );
        let over = fetch("signature-over").await.unwrap();
        assert!(
            matches!(&over, Err(FetchError::Http { url, reason })
                if url.ends_with("/manifest.json.sig") && reason.contains("larger than 1024 bytes")),
            "{over:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_redirect_is_not_followed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rel/manifest.json"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", "http://evil.example/m.json"),
            )
            .mount(&server)
            .await;
        let url = format!("{}/rel/manifest.json", server.uri());
        let got = tokio::task::spawn_blocking(move || fetch_manifest(&url))
            .await
            .unwrap();
        assert!(
            matches!(&got, Err(FetchError::Http { reason, .. }) if reason.contains("302")),
            "{got:?}"
        );
    }

    fn package_bytes() -> Vec<u8> {
        (0..200_000u32).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn package_urls_resolve_beside_the_manifest() {
        assert_eq!(
            package_url("https://u.example/rel/manifest.json", "prro.exe"),
            "https://u.example/rel/prro.exe"
        );
        assert_eq!(
            package_url("https://u.example/rel/manifest.json", "https://cdn/x.exe"),
            "https://cdn/x.exe"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_truncated_download_is_resumed_with_a_range_request() {
        let bytes = package_bytes();
        let cut = 70_001usize;
        let server = MockServer::start().await;
        // Only a Range request for exactly the missing tail is answered with it.
        Mock::given(method("GET"))
            .and(path("/pkg"))
            .and(header("Range", format!("bytes={cut}-").as_str()))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(bytes[cut..].to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(&bytes);
        let part =
            crate::update::state::with_suffix(&staged_package_path(dir.path(), &release), ".part");
        std::fs::write(&part, &bytes[..cut]).unwrap();
        let url = format!("{}/pkg", server.uri());
        let staging = dir.path().to_path_buf();
        let r = release.clone();
        let got = tokio::task::spawn_blocking(move || {
            download(&url, &staging, &r, &plenty, T, &NOT_CANCELLED)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(std::fs::read(&got).unwrap(), bytes);
        assert!(!part.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cut_connection_leaves_a_part_that_the_next_try_finishes() {
        let bytes = package_bytes();
        let server = MockServer::start().await;
        // The first answer stops short (the server sends only part of the body).
        Mock::given(method("GET"))
            .and(path("/pkg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes[..1000].to_vec()))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/pkg"))
            .and(header("Range", "bytes=1000-"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(bytes[1000..].to_vec()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(&bytes);
        let url = format!("{}/pkg", server.uri());
        let (u, s, r) = (url.clone(), dir.path().to_path_buf(), release.clone());
        let first =
            tokio::task::spawn_blocking(move || download(&u, &s, &r, &plenty, T, &NOT_CANCELLED))
                .await
                .unwrap();
        assert!(matches!(first, Err(FetchError::Http { .. })), "{first:?}");
        let (u, s, r) = (url, dir.path().to_path_buf(), release.clone());
        let second =
            tokio::task::spawn_blocking(move || download(&u, &s, &r, &plenty, T, &NOT_CANCELLED))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(std::fs::read(second).unwrap(), bytes);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_package_with_another_hash_is_thrown_away() {
        let bytes = package_bytes();
        let mut evil = bytes.clone();
        evil[5] ^= 0xFF;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/pkg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(evil))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(&bytes);
        let (u, s, r) = (
            format!("{}/pkg", server.uri()),
            dir.path().to_path_buf(),
            release.clone(),
        );
        let got =
            tokio::task::spawn_blocking(move || download(&u, &s, &r, &plenty, T, &NOT_CANCELLED))
                .await
                .unwrap();
        assert!(
            matches!(got, Err(FetchError::Refused(Refusal::HashMismatch))),
            "{got:?}"
        );
        assert!(!staged_package_path(dir.path(), &release).exists());
        let part =
            crate::update::state::with_suffix(&staged_package_path(dir.path(), &release), ".part");
        assert!(!part.exists());
    }

    /// The free space asked for, exactly: what is still to download plus 64 MiB (a `.part`
    /// already there counts as downloaded). One byte less — refused before the source is
    /// asked, saying how much was needed; exactly that much — the download goes ahead.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_free_space_asked_for_is_the_rest_of_the_package_plus_64_mib() {
        const MIB64: u64 = 64 * 1024 * 1024;
        let bytes = package_bytes();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/pkg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .mount(&server)
            .await;
        let url = format!("{}/pkg", server.uri());
        let size = bytes.len() as u64;
        for have in [0usize, 1000] {
            let dir = tempfile::tempdir().unwrap();
            let release = release_for(&bytes);
            if have > 0 {
                let part = crate::update::state::with_suffix(
                    &staged_package_path(dir.path(), &release),
                    ".part",
                );
                std::fs::write(&part, &bytes[..have]).unwrap();
            }
            let needed = size - have as u64 + MIB64;
            let (u, s, r) = (url.clone(), dir.path().to_path_buf(), release.clone());
            let short = tokio::task::spawn_blocking(move || {
                let space = move |_: &Path| -> std::io::Result<u64> { Ok(needed - 1) };
                download(&u, &s, &r, &space, T, &NOT_CANCELLED)
            })
            .await
            .unwrap();
            assert!(
                matches!(short, Err(FetchError::NoSpace { needed: n, available: a, .. })
                    if n == needed && a == needed - 1),
                "have {have}: {short:?}"
            );
            let (u, s, r) = (url.clone(), dir.path().to_path_buf(), release.clone());
            let exact = tokio::task::spawn_blocking(move || {
                let space = move |_: &Path| -> std::io::Result<u64> { Ok(needed) };
                download(&u, &s, &r, &space, T, &NOT_CANCELLED)
            })
            .await
            .unwrap();
            let got = exact.unwrap_or_else(|e| panic!("have {have}: {e}"));
            assert_eq!(std::fs::read(got).unwrap(), bytes);
        }
    }

    /// A `.part` that is already the whole package is verified and taken as it is — the
    /// source is not asked (here it could not be: nothing listens there).
    #[test]
    fn a_complete_part_is_taken_without_asking_the_source() {
        let bytes = package_bytes();
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(&bytes);
        let part =
            crate::update::state::with_suffix(&staged_package_path(dir.path(), &release), ".part");
        std::fs::write(&part, &bytes).unwrap();
        let got = download(
            "http://127.0.0.1:9/never",
            dir.path(),
            &release,
            &plenty,
            T,
            &NOT_CANCELLED,
        )
        .expect("taken without a request");
        assert_eq!(std::fs::read(&got).unwrap(), bytes);
        assert!(!part.exists());
    }

    /// A `.part` longer than the package is thrown away and the whole package downloaded
    /// again (never resumed past its end).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_part_longer_than_the_package_is_downloaded_again() {
        let bytes = package_bytes();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/pkg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(&bytes);
        let part =
            crate::update::state::with_suffix(&staged_package_path(dir.path(), &release), ".part");
        let mut longer = bytes.clone();
        longer.extend_from_slice(b"0123456789");
        std::fs::write(&part, &longer).unwrap();
        let (u, s, r) = (
            format!("{}/pkg", server.uri()),
            dir.path().to_path_buf(),
            release.clone(),
        );
        let got =
            tokio::task::spawn_blocking(move || download(&u, &s, &r, &plenty, T, &NOT_CANCELLED))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(std::fs::read(got).unwrap(), bytes);
    }

    /// A resumed download takes only the bytes still missing, even when the source sends more
    /// (a tail followed by anything else): the package comes out whole.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_resume_takes_only_the_missing_bytes() {
        let bytes = package_bytes();
        let cut = 70_001usize;
        let mut tail_and_more = bytes[cut..].to_vec();
        tail_and_more.extend_from_slice(&[0xEE; 5000]);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/pkg"))
            .and(header("Range", format!("bytes={cut}-").as_str()))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(tail_and_more))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(&bytes);
        let part =
            crate::update::state::with_suffix(&staged_package_path(dir.path(), &release), ".part");
        std::fs::write(&part, &bytes[..cut]).unwrap();
        let (u, s, r) = (
            format!("{}/pkg", server.uri()),
            dir.path().to_path_buf(),
            release.clone(),
        );
        let got =
            tokio::task::spawn_blocking(move || download(&u, &s, &r, &plenty, T, &NOT_CANCELLED))
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(std::fs::read(got).unwrap(), bytes);
    }

    #[test]
    fn no_download_without_free_space() {
        let bytes = package_bytes();
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(&bytes);
        let full = |_: &Path| -> std::io::Result<u64> { Ok(10) };
        // The address is never asked: the check comes first.
        let got = download(
            "http://127.0.0.1:9/never",
            dir.path(),
            &release,
            &full,
            T,
            &NOT_CANCELLED,
        );
        assert!(matches!(got, Err(FetchError::NoSpace { .. })), "{got:?}");
    }

    /// The second signature file is `<manifest address>.sig2`, asked of the same source. Every
    /// outcome is an answer: its bytes up to the 64 KiB cap INCLUSIVE; `404` — missing; one
    /// byte over the cap — too large; anything else — could not be fetched (another status, a
    /// redirect, which is not followed, nothing listening).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_second_file_is_asked_beside_the_manifest_and_every_outcome_is_an_answer() {
        assert_eq!(MAX_SECOND_SIGNATURE_BYTES, 65_536);
        let cap = usize::try_from(MAX_SECOND_SIGNATURE_BYTES).unwrap();
        let server = MockServer::start().await;
        for (dir, answer) in [
            (
                "at-cap",
                ResponseTemplate::new(200).set_body_bytes(vec![b's'; cap]),
            ),
            (
                "over",
                ResponseTemplate::new(200).set_body_bytes(vec![b's'; cap + 1]),
            ),
            (
                "short",
                ResponseTemplate::new(200).set_body_string("ed25519 00\n"),
            ),
            ("failing", ResponseTemplate::new(500)),
            (
                "moved",
                ResponseTemplate::new(302).insert_header("Location", "http://evil.example/x"),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(format!("/{dir}/manifest.json.sig2")))
                .respond_with(answer)
                .mount(&server)
                .await;
        }
        let ask = |dir: &str| {
            let url = format!("{}/{dir}/manifest.json", server.uri());
            tokio::task::spawn_blocking(move || fetch_second_signature(&url))
        };
        assert_eq!(
            ask("at-cap").await.unwrap(),
            SecondSignatureFile::Found(vec![b's'; cap])
        );
        assert_eq!(ask("over").await.unwrap(), SecondSignatureFile::TooLarge);
        assert_eq!(
            ask("short").await.unwrap(),
            SecondSignatureFile::Found(b"ed25519 00\n".to_vec())
        );
        assert_eq!(ask("absent").await.unwrap(), SecondSignatureFile::Missing);
        for (dir, says) in [("failing", "500"), ("moved", "302")] {
            let got = ask(dir).await.unwrap();
            assert!(
                matches!(&got, SecondSignatureFile::Unfetchable(why)
                    if why.contains(says) && why.contains(&format!("/{dir}/manifest.json.sig2"))),
                "{dir}: {got:?}"
            );
        }
        let nobody = tokio::task::spawn_blocking(|| {
            fetch_second_signature("http://127.0.0.1:9/rel/manifest.json")
        })
        .await
        .unwrap();
        assert!(
            matches!(&nobody, SecondSignatureFile::Unfetchable(_)),
            "{nobody:?}"
        );
        // Asked exactly at `<manifest>.sig2`, nothing else.
        let asked: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert!(
            asked.iter().all(|p| p.ends_with("/manifest.json.sig2")),
            "{asked:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_manifest_and_its_signature_are_fetched_from_the_configured_address_only() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rel/manifest.json"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"{}".to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rel/manifest.json.sig"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ed25519 00"))
            .expect(1)
            .mount(&server)
            .await;
        let url = format!("{}/rel/manifest.json", server.uri());
        let (m, s) = tokio::task::spawn_blocking(move || fetch_manifest(&url))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m, b"{}");
        assert_eq!(s, "ed25519 00");
    }
}
