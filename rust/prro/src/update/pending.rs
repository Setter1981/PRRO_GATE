//! "An update pending" — since when this gateway has had a release staged and waiting, kept
//! where the updater keeps its own switches (`gateway_meta`, migration `045`; no migration of
//! its own): the wait that lets a NORMAL release, after `[updates] escalate_after_days`, be
//! installed as an urgent one (`controller::UpdateController::as_installed`).
//!
//! * [`note`] — a release is staged: the first time is kept (`update.pending_since`), whatever
//!   release follows — a newer one that replaces a waiting one inherits the wait;
//! * [`clear`] — a release was installed (the new program's confirmation) or a check found
//!   nothing newer: the wait ends;
//! * [`since`] — the gateway's own clock: a "first seen" in the FUTURE means the clock was set
//!   back; it is replaced by now — the count starts again, it neither waits forever nor
//!   installs at once;
//! * [`recorded_since`] — the same, for a report: it reads and changes nothing;
//! * [`report_waited`] — once per release: a WARNING audit row
//!   [`crate::problems::KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT`], which the problem journal (and
//!   with it the telemetry) takes like any problem — `code` = the version as `V0_2_5`.
//!
//! Single statements on `gateway_meta`, outside every transaction of the write path; a failure
//! is logged and changes nothing else (the release then simply keeps waiting).

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::manifest::{Release, Version};
use crate::db::models::enums::Severity;
use crate::problems::store;

/// When this gateway first had a release staged and waiting (RFC 3339).
pub const SINCE_KEY: &str = "update.pending_since";
/// The release whose long wait was reported (its version).
pub const REPORTED_KEY: &str = "update.waited_reported";

/// A release is staged and waits: keep the first time (an existing one stays).
pub async fn note(pool: &SqlitePool, now: DateTime<Utc>) {
    if let Err(e) = store::meta_init(pool, SINCE_KEY, &now.to_rfc3339()).await {
        tracing::warn!(target: "prro::update", error = %e, "the pending update's first time was not kept");
    }
}

/// The wait ends: a release was installed, or nothing newer is offered.
pub async fn clear(pool: &SqlitePool) {
    if let Err(e) = sqlx::query("DELETE FROM gateway_meta WHERE key IN (?, ?)")
        .bind(SINCE_KEY)
        .bind(REPORTED_KEY)
        .execute(pool)
        .await
    {
        tracing::warn!(target: "prro::update", error = %e, "the pending update's wait was not cleared");
    }
}

/// Since when a release has been pending, by the gateway's own clock `now`. `None` — none is
/// recorded. A time after `now` (the clock was set back) or one that cannot be read is
/// replaced by `now`: the count starts again.
pub async fn since(pool: &SqlitePool, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let stored = match store::meta_get(pool, SINCE_KEY).await {
        Ok(stored) => stored?,
        Err(e) => {
            tracing::warn!(target: "prro::update", error = %e, "the pending update's first time could not be read");
            return None;
        }
    };
    match DateTime::parse_from_rfc3339(&stored) {
        Ok(at) if at.with_timezone(&Utc) <= now => Some(at.with_timezone(&Utc)),
        read => {
            tracing::warn!(
                target: "prro::update",
                stored = %stored,
                set_back = read.is_ok(),
                "the pending update's first time is in the future or unreadable (the clock was set back?): the count starts again now"
            );
            if let Err(e) = store::meta_set(pool, SINCE_KEY, &now.to_rfc3339()).await {
                tracing::warn!(target: "prro::update", error = %e, "the pending update's first time was not reset");
            }
            Some(now)
        }
    }
}

/// [`since`] for a reader that changes nothing (a report): what is recorded, or `None` — none is,
/// it cannot be read, or it is after `now` (left as it is for [`since`] to replace).
pub async fn recorded_since(pool: &SqlitePool, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let stored = store::meta_get(pool, SINCE_KEY).await.ok()??;
    let at = DateTime::parse_from_rfc3339(&stored)
        .ok()?
        .with_timezone(&Utc);
    (at <= now).then_some(at)
}

/// The version as a journal code: `0.2.5` → `V0_2_5` (a code token, `problems::safe_code`).
pub fn version_code(version: Version) -> String {
    format!("V{}_{}_{}", version.major, version.minor, version.patch)
}

/// Report — once per release — that `release` waited `waited` (since `since`) for a moment with
/// every shift closed and is installed as an urgent one from now on.
pub async fn report_waited(
    pool: &SqlitePool,
    release: &Release,
    since: DateTime<Utc>,
    waited: chrono::Duration,
    threshold_days: u32,
) {
    let version = release.version.to_string();
    match store::meta_get(pool, REPORTED_KEY).await {
        Ok(Some(reported)) if reported == version => return,
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(target: "prro::update", error = %e, "whether the long wait was reported could not be read");
            return;
        }
    }
    tracing::warn!(
        target: "prro::update",
        %version,
        days = waited.num_days(),
        "a normal release found no moment with every shift closed for {} day(s); it is installed between documents from now on, as an urgent one",
        waited.num_days()
    );
    super::audit(
        pool,
        crate::problems::KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT,
        Severity::Warning,
        &serde_json::json!({
            "version": version,
            "code": version_code(release.version),
            "days": waited.num_days(),
            "since": since.to_rfc3339(),
            "threshold_days": threshold_days,
        }),
    )
    .await;
    if let Err(e) = store::meta_set(pool, REPORTED_KEY, &version).await {
        tracing::warn!(target: "prro::update", error = %e, "the long wait's report was not remembered");
    }
}
