//! Related services (the WebCheck tee inside 1C, the WebCheck mirror) seen through their
//! heartbeat files — the reader of `docs/operations/companion-heartbeat.md`:
//! `<companions_dir>/<component>.heartbeat.json` (every other name is ignored — the writers'
//! temporary files are `<name>.<pid>.tmp`), rewritten at least every 60 s.
//!
//! States: `stopped` (`counters.stopped == 1`, any age — ended on its own), `alive`
//! (`updated_at` within 180 s), `stale` (older: killed, crashed, hung, or its host is not
//! running). An unreadable or unparsable file is "no new data this cycle" — never "dead", never
//! a crash, never a problem (a writer renames over the file; `std::fs` opens with read, write
//! AND delete sharing on Windows, so the rename is never blocked by this reader). Counters are
//! cumulative per (pid, started_at) — a change of either is a reset — unless the heartbeat's
//! optional `counters_since` says otherwise (`install`: kept across the writer's restarts);
//! the counters, `counters_since` and the optional `host` object are forwarded as they are,
//! read by no rule here.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use prro_telemetry_contract::{Companion, CompanionError, Heartbeat};

/// Stale past this age of `updated_at` (3 × the 60 s period).
pub const STALE_AFTER_SECS: i64 = 180;
pub const MAX_FILES: usize = 32;
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// The tee lives and dies with 1C: its file going stale is normal (1C closed), so a stale tee
/// is a state in the report, never a journal problem.
pub const TEE_COMPONENT: &str = "webcheck-tee";

/// The default folder: `%ProgramData%\PrroWebCheckTee\companions` on Windows (where the
/// writers put it), else a `companions` folder beside the main database.
pub fn default_dir(db_path: &Path) -> PathBuf {
    if cfg!(windows) {
        if let Some(pd) = std::env::var_os("ProgramData") {
            return PathBuf::from(pd).join("PrroWebCheckTee").join("companions");
        }
    }
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("companions"))
        .unwrap_or_else(|| PathBuf::from("companions"))
}

/// One heartbeat file as read this cycle.
#[derive(Debug, Clone, PartialEq)]
// Short-lived, one per file per cycle: the size difference does not matter.
#[allow(clippy::large_enum_variant)]
pub enum Seen {
    Ok {
        companion: Companion,
        texts: Vec<String>,
    },
    /// Unreadable / unparsable this cycle (its file-name token) — no new data, nothing more.
    NoData(String),
}

/// The component name as a code token (`webcheck-mirror` → `WEBCHECK_MIRROR`).
pub fn component_token(name: &str) -> String {
    let t: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    if t.starts_with(|c: char| c.is_ascii_uppercase()) {
        t
    } else {
        format!("C_{t}")
    }
}

/// `stopped`, `alive` or `stale`.
pub fn state_of(hb: &Heartbeat, now: DateTime<Utc>) -> &'static str {
    if hb.counters.get("stopped") == Some(&1) {
        return "stopped";
    }
    let fresh = DateTime::parse_from_rfc3339(&hb.updated_at)
        .ok()
        .is_some_and(|t| (now - t.with_timezone(&Utc)).num_seconds() <= STALE_AFTER_SECS);
    if fresh {
        "alive"
    } else {
        "stale"
    }
}

/// Whether a companion in this state is a journal problem: a stale long-running service
/// (the mirror), never the tee.
pub fn is_problem(companion: &Companion) -> bool {
    companion.state == "stale" && companion.component != TEE_COMPONENT
}

/// Read every heartbeat in `dir` at `now`. Texts of `last_errors` are returned beside the
/// companion (they go out only at level 2).
pub fn read_all(dir: &Path, now: DateTime<Utc>) -> Vec<Seen> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<_> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".heartbeat.json"))
        .collect();
    names.sort_by_key(|e| e.file_name());
    names
        .into_iter()
        .take(MAX_FILES)
        .map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let token = component_token(name.trim_end_matches(".heartbeat.json"));
            let too_big = e
                .metadata()
                .map(|m| m.len() > MAX_FILE_BYTES)
                .unwrap_or(true);
            let parsed = (!too_big)
                .then(|| std::fs::read(e.path()).ok())
                .flatten()
                .and_then(|b| serde_json::from_slice::<Heartbeat>(&b).ok());
            let Some(hb) = parsed else {
                return Seen::NoData(token);
            };
            let state = state_of(&hb, now);
            let texts = hb.last_errors.iter().map(|e| e.text.clone()).collect();
            Seen::Ok {
                companion: Companion {
                    component: hb.component.chars().take(64).collect(),
                    version: Some(hb.version.chars().take(64).collect()),
                    pid: Some(hb.pid),
                    started_at: Some(hb.started_at),
                    updated_at: Some(hb.updated_at),
                    stale: state == "stale",
                    state: state.to_string(),
                    rss_bytes: hb.rss_bytes,
                    counters: hb
                        .counters
                        .into_iter()
                        .take(64)
                        .map(|(k, v)| (k.chars().take(64).collect(), v))
                        .collect(),
                    host: hb.host.into_iter().take(32).collect(),
                    last_errors: hb
                        .last_errors
                        .into_iter()
                        .take(20)
                        .map(|e| CompanionError {
                            at: e.at,
                            kind: e.kind.chars().take(64).collect(),
                            text: None,
                        })
                        .collect(),
                    // A general field of any heartbeat, forwarded as written (cut): the
                    // collector reads its counters by it.
                    counters_since: hb.counters_since.map(|s| s.chars().take(32).collect()),
                },
                texts,
            }
        })
        .collect()
}
