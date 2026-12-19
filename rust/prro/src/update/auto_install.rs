//! "Only by the button" — the client's right to forbid the AUTOMATIC install of the gateway's
//! own update. ONE implementation ([`set`], [`mode`]) behind both entrances (operator rule
//! "єдинообразие"): `prro admin update auto on|off` — answered by the running service through
//! its control channel, or, the service stopped, run on the database directly — and the switch
//! in the admin page's block «Оновлення програми».
//!
//! * Stored in `gateway_meta` (migration `045`) under [`META_KEY`] — `on` / `off`; no row: on.
//!   Beside the telemetry consent, kept the same way. Not in the config file, never in a
//!   manifest: only [`set`] writes it, and only the operator's two entrances call it — nothing
//!   read from the network reaches it.
//! * With the ban on ([`AutoInstall::OnRequest`]) the gateway still checks, downloads and
//!   stages, and shows what waits; only the update loop's OWN install is withheld — a normal
//!   release or an urgent one, at a quiet moment or after a restart alike. The operator's
//!   `install` is untouched: the same [`super::decision::decide`] as always, no override.
//! * The loop reads it at every look before it installs (`install_when_quiet`), never once at
//!   boot: a change takes effect without a restart. A switch it cannot read withholds the
//!   install (the safe side of a doubt: nothing is installed by itself; the operator still can).
//! * Every change is audited ([`super::events::AUTO_INSTALL_SET`]: the old and the new
//!   position and the entrance); setting the position already in force writes nothing — no row
//!   — and says so.

use std::path::Path;

use serde::Serialize;
use sqlx::SqlitePool;

use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::problems::store;

/// The `gateway_meta` key of the switch.
pub const META_KEY: &str = "update.auto_install";

/// The entrance the command line's changes are audited under (the admin page's is
/// [`crate::admin_ui::AUDIT_ACTOR`]).
pub const VIA_CLI: &str = "cli";

/// Who installs a staged release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoInstall {
    /// The default: the update loop installs it by itself when the rules allow.
    Automatic,
    /// Only the operator's `install` (the command line, the admin page's button).
    OnRequest,
}

impl AutoInstall {
    /// The switch's position: `on` / `off` (the command line's word, the status line's, and
    /// what is stored).
    pub fn switch(self) -> &'static str {
        match self {
            AutoInstall::Automatic => "on",
            AutoInstall::OnRequest => "off",
        }
    }

    /// What the position means, in words (the command line's answer).
    pub fn meaning(self) -> &'static str {
        match self {
            AutoInstall::Automatic => {
                "a staged release is installed by the gateway itself when the rules allow"
            }
            AutoInstall::OnRequest => {
                "releases are still checked, downloaded and staged; one is installed only on the \
                 operator's request (`prro admin update install`, the admin page's button), by \
                 the same rules"
            }
        }
    }
}

/// The position in force. No row — [`AutoInstall::Automatic`] (the default); `on` — automatic;
/// `off` — on request. Any other value (no version of this program writes one) is the ban: the
/// row exists only because the switch was used, and in doubt nothing is installed by itself.
pub async fn mode(pool: &SqlitePool) -> sqlx::Result<AutoInstall> {
    Ok(match store::meta_get(pool, META_KEY).await?.as_deref() {
        None | Some("on") => AutoInstall::Automatic,
        Some(_) => AutoInstall::OnRequest,
    })
}

/// What [`set`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Set {
    Changed {
        from: AutoInstall,
        to: AutoInstall,
    },
    /// Already in that position: nothing written, no audit row.
    Unchanged(AutoInstall),
}

impl Set {
    /// The command line's one line.
    pub fn line(self) -> String {
        match self {
            Set::Changed { from, to } => format!(
                "UPDATE_AUTO_INSTALL OK {} (was {}): {}",
                to.switch(),
                from.switch(),
                to.meaning()
            ),
            Set::Unchanged(now) => format!(
                "UPDATE_AUTO_INSTALL OK already {}: nothing changed",
                now.switch()
            ),
        }
    }
}

/// Put the switch in position `to`; `via` names the entrance in the audit row (its actor and
/// its payload). The position already in force: nothing is written ([`Set::Unchanged`]).
pub async fn set(pool: &SqlitePool, to: AutoInstall, via: &str) -> sqlx::Result<Set> {
    let from = mode(pool).await?;
    if from == to {
        return Ok(Set::Unchanged(to));
    }
    store::meta_set(pool, META_KEY, to.switch()).await?;
    let payload = serde_json::json!({ "from": from.switch(), "to": to.switch(), "via": via });
    audit_log::append(
        pool,
        "update",
        "gateway",
        super::events::AUTO_INSTALL_SET,
        Severity::Info,
        Some(via),
        Some(&payload.to_string()),
    )
    .await?;
    Ok(Set::Changed { from, to })
}

/// The position with the service stopped, for `status`: read without migrating and without
/// the process lock. `None` — the database cannot be read (there is none yet, or it is older
/// than migration `045`).
pub async fn mode_of_stopped(db_path: &Path) -> Option<AutoInstall> {
    let pool = crate::db::open_pool_no_migrate(db_path).await.ok()?;
    let read = mode(&pool).await.ok();
    pool.close().await;
    read
}

/// `prro admin update auto on|off` with the service stopped: [`set`] on the database itself,
/// under the settings lock — as `prro admin telemetry` does.
pub async fn set_stopped(cfg: &crate::config::AppConfig, to: AutoInstall) -> Result<Set, String> {
    let pools = crate::admin::open_for_settings(cfg)
        .await
        .map_err(|e| e.to_string())?;
    let result = set(&pools.main, to, VIA_CLI)
        .await
        .map_err(|e| format!("database: {e}"));
    pools.secure.close().await;
    pools.main.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn migrated() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_pool(&dir.path().join("m.db"))
            .await
            .unwrap();
        (dir, pool)
    }

    /// The `UPDATE_AUTO_INSTALL_SET` rows: (actor, payload), oldest first.
    async fn rows(pool: &SqlitePool) -> Vec<(Option<String>, serde_json::Value)> {
        let rows: Vec<(Option<String>, String)> = sqlx::query_as(
            "SELECT actor, event_payload_json FROM audit_log \
             WHERE entity_type = 'update' AND event_type = ? ORDER BY audit_id",
        )
        .bind(super::super::events::AUTO_INSTALL_SET)
        .fetch_all(pool)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(a, p)| (a, serde_json::from_str(&p).unwrap()))
            .collect()
    }

    /// No row is automatic; `on` automatic; `off` on request; a value no program writes is the
    /// ban (the safe side).
    #[tokio::test]
    async fn no_row_is_automatic_and_an_unknown_value_is_the_ban() {
        let (_dir, pool) = migrated().await;
        assert_eq!(mode(&pool).await.unwrap(), AutoInstall::Automatic);
        for (stored, read) in [
            ("on", AutoInstall::Automatic),
            ("off", AutoInstall::OnRequest),
            ("ON", AutoInstall::OnRequest),
            ("", AutoInstall::OnRequest),
            ("true", AutoInstall::OnRequest),
        ] {
            store::meta_set(&pool, META_KEY, stored).await.unwrap();
            assert_eq!(mode(&pool).await.unwrap(), read, "{stored:?}");
        }
    }

    /// A change writes the position and ONE audit row (old, new, entrance); setting the position
    /// in force writes neither and says so.
    #[tokio::test]
    async fn a_change_is_audited_once_and_a_no_op_writes_nothing() {
        let (_dir, pool) = migrated().await;
        // Already automatic (no row): nothing written, not even the row.
        let same = set(&pool, AutoInstall::Automatic, VIA_CLI).await.unwrap();
        assert_eq!(same, Set::Unchanged(AutoInstall::Automatic));
        assert_eq!(
            same.line(),
            "UPDATE_AUTO_INSTALL OK already on: nothing changed"
        );
        assert_eq!(store::meta_get(&pool, META_KEY).await.unwrap(), None);
        assert!(rows(&pool).await.is_empty());

        let off = set(&pool, AutoInstall::OnRequest, VIA_CLI).await.unwrap();
        assert_eq!(
            off,
            Set::Changed {
                from: AutoInstall::Automatic,
                to: AutoInstall::OnRequest
            }
        );
        assert!(
            off.line()
                .starts_with("UPDATE_AUTO_INSTALL OK off (was on): releases are still checked"),
            "{}",
            off.line()
        );
        assert_eq!(
            store::meta_get(&pool, META_KEY).await.unwrap().as_deref(),
            Some("off")
        );
        assert_eq!(mode(&pool).await.unwrap(), AutoInstall::OnRequest);
        let written = rows(&pool).await;
        assert_eq!(written.len(), 1, "{written:?}");
        assert_eq!(written[0].0.as_deref(), Some("cli"));
        assert_eq!(
            written[0].1,
            serde_json::json!({ "from": "on", "to": "off", "via": "cli" })
        );

        // The same again: no second row.
        let again = set(&pool, AutoInstall::OnRequest, "admin_ui")
            .await
            .unwrap();
        assert_eq!(again, Set::Unchanged(AutoInstall::OnRequest));
        assert_eq!(
            again.line(),
            "UPDATE_AUTO_INSTALL OK already off: nothing changed"
        );
        assert_eq!(rows(&pool).await.len(), 1);

        // And back, from the admin page.
        let on = set(&pool, AutoInstall::Automatic, "admin_ui")
            .await
            .unwrap();
        assert_eq!(
            on,
            Set::Changed {
                from: AutoInstall::OnRequest,
                to: AutoInstall::Automatic
            }
        );
        assert_eq!(mode(&pool).await.unwrap(), AutoInstall::Automatic);
        let written = rows(&pool).await;
        assert_eq!(written.len(), 2, "{written:?}");
        assert_eq!(written[1].0.as_deref(), Some("admin_ui"));
        assert_eq!(
            written[1].1,
            serde_json::json!({ "from": "off", "to": "on", "via": "admin_ui" })
        );
    }

    /// The stopped service's read: the position of an existing database; `None` without one
    /// (and no file is created by looking).
    #[tokio::test]
    async fn the_stopped_read_sees_the_position_and_creates_nothing() {
        let (dir, pool) = migrated().await;
        let db = dir.path().join("m.db");
        assert_eq!(mode_of_stopped(&db).await, Some(AutoInstall::Automatic));
        set(&pool, AutoInstall::OnRequest, VIA_CLI).await.unwrap();
        assert_eq!(mode_of_stopped(&db).await, Some(AutoInstall::OnRequest));
        let missing = dir.path().join("none.db");
        assert_eq!(mode_of_stopped(&missing).await, None);
        assert!(!missing.exists());
    }
}
