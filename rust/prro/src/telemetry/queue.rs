//! The bounded on-disk queue of reports waiting for the collector.
//!
//! One file per report, `<seq:020>.l<level>.json` — the JSON exactly as it will be sent
//! (gzipped at send time), in a folder beside the main database (never the database itself:
//! the fiscal database takes no telemetry writes). Kept: at most `queue_max_reports` files and
//! `queue_max_bytes` bytes — past either, the OLDEST is dropped and counted. `last-sent.json`
//! holds the last report the collector accepted — or what an installation that waits for
//! admission sent last, its card (the "Що надсилається" page shows it).
//!
//! A report the collector refused for itself ([`super::runner`]: answered 4xx three times) is
//! SET ASIDE into [`REFUSED_DIR`] inside the queue folder — kept as it was, the newest
//! [`REFUSED_KEPT`] of them, never sent again — so it no longer holds up the ones after it.

use std::path::{Path, PathBuf};

pub const LAST_SENT: &str = "last-sent.json";
/// The folder (inside the queue folder) of the reports set aside.
pub const REFUSED_DIR: &str = "refused";
/// How many reports set aside are kept (the newest).
pub const REFUSED_KEPT: usize = 20;

/// A queued report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub path: PathBuf,
    pub seq: u64,
    pub level: u8,
    pub bytes: u64,
}

fn parse_name(name: &str) -> Option<(u64, u8)> {
    let stem = name.strip_suffix(".json")?;
    let (seq, level) = stem.split_once(".l")?;
    Some((seq.parse().ok()?, level.parse().ok()?))
}

/// The queued reports, oldest first.
pub fn list(dir: &Path) -> Vec<Queued> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Queued> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let (seq, level) = parse_name(&name)?;
            let bytes = e.metadata().ok()?.len();
            Some(Queued {
                path: e.path(),
                seq,
                level,
                bytes,
            })
        })
        .collect();
    out.sort_by_key(|q| q.seq);
    out
}

/// Bytes held by the queue.
pub fn total_bytes(dir: &Path) -> u64 {
    list(dir).iter().map(|q| q.bytes).sum()
}

/// Put a report into the queue, then drop the oldest past the bounds. Returns how many were
/// dropped.
pub fn push(
    dir: &Path,
    seq: u64,
    level: u8,
    json: &[u8],
    max_reports: u64,
    max_bytes: u64,
) -> std::io::Result<u64> {
    std::fs::create_dir_all(dir)?;
    let name = format!("{seq:020}.l{level}.json");
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, dir.join(&name))?;
    let mut items = list(dir);
    let mut dropped = 0;
    let mut bytes: u64 = items.iter().map(|q| q.bytes).sum();
    while !items.is_empty()
        && (items.len() as u64 > max_reports.max(1) || bytes > max_bytes)
        && items.len() > 1
    {
        let oldest = items.remove(0);
        if std::fs::remove_file(&oldest.path).is_ok() {
            dropped += 1;
            bytes = bytes.saturating_sub(oldest.bytes);
        }
    }
    Ok(dropped)
}

/// Remove queued reports — and reports set aside — : all (`None`), or those made at `level` or
/// above.
pub fn purge(dir: &Path, at_or_above: Option<u8>) {
    for q in list(dir).into_iter().chain(refused(dir)) {
        if at_or_above.is_none_or(|l| q.level >= l) {
            let _ = std::fs::remove_file(&q.path);
        }
    }
    if at_or_above.is_none() || at_or_above == Some(2) {
        // The last-sent copy shows what left; it stays (it is the operator's record), but a
        // level-2 copy is removed with the level-2 reports.
        if let Ok(text) = std::fs::read_to_string(dir.join(LAST_SENT)) {
            if text.contains("\"consent_level\": 2") || text.contains("\"consent_level\":2") {
                let _ = std::fs::remove_file(dir.join(LAST_SENT));
            }
        }
    }
}

/// The reports set aside, oldest first.
pub fn refused(dir: &Path) -> Vec<Queued> {
    list(&dir.join(REFUSED_DIR))
}

/// Set a queued report aside: move it into [`REFUSED_DIR`] as it is, then keep only the newest
/// [`REFUSED_KEPT`] there.
pub fn set_aside(dir: &Path, item: &Queued) -> std::io::Result<()> {
    let aside = dir.join(REFUSED_DIR);
    std::fs::create_dir_all(&aside)?;
    let name = item
        .path
        .file_name()
        .ok_or_else(|| std::io::Error::other("a queued report without a name"))?;
    std::fs::rename(&item.path, aside.join(name))?;
    let kept = refused(dir);
    for old in kept.iter().take(kept.len().saturating_sub(REFUSED_KEPT)) {
        let _ = std::fs::remove_file(&old.path);
    }
    Ok(())
}

/// Mark a queued report delivered: it becomes `last-sent.json`.
pub fn delivered(dir: &Path, item: &Queued) -> std::io::Result<()> {
    std::fs::rename(&item.path, dir.join(LAST_SENT))
}

/// `json` left this PC without a report leaving the queue: the admission card, or a report the
/// collector did not take because it does not know us. `last-sent.json` is the operator's
/// record of what left, so it holds that now.
pub fn sent_unqueued(dir: &Path, json: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(LAST_SENT), json)
}

/// The last report (or admission card) that left this PC, exactly as sent (uncompressed).
pub fn last_sent(dir: &Path) -> Option<Vec<u8>> {
    std::fs::read(dir.join(LAST_SENT)).ok()
}
