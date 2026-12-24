//! The operator's consent — ONE implementation for the admin page and `prro admin telemetry`.
//!
//! Level 0 (default) — nothing is sent; 1 — "Статистика та помилки"; 2 — also "Розширена
//! діагностика". Stored in `gateway_meta` (read by the loop at every tick: a change takes
//! effect on the fly), audited on every change. Turning a level on needs `[telemetry] url`.
//! Going to 0 purges the queue; going down from 2 purges the queued level-2 reports (the
//! cases in them never leave).

use std::path::Path;

use sqlx::SqlitePool;

use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::problems::store;

pub const AUDIT_ENTITY_TYPE: &str = "gateway";
pub const AUDIT_ENTITY_ID: &str = "telemetry";
pub const EVENT_LEVEL_SET: &str = "TELEMETRY_CONSENT_SET";

/// Why a level cannot be set.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConsentError {
    #[error(
        "у налаштуваннях шлюзу не вказано адресу збору ([telemetry] url) — надсилання не можна \
         увімкнути"
    )]
    NoAddress,
    #[error(
        "рівень {0} не існує (0 — вимкнено, 1 — статистика та помилки, 2 — розширена діагностика)"
    )]
    NoSuchLevel(u8),
    #[error("збій бази даних: {0}")]
    Database(String),
}

/// The level in force (0 when never set).
pub async fn level(pool: &SqlitePool) -> sqlx::Result<u8> {
    Ok(store::meta_get(pool, super::META_LEVEL)
        .await?
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|l| *l <= 2)
        .unwrap_or(0))
}

/// Set the level to `new` (`actor` names who in the audit row). Returns the level before.
pub async fn set_level(
    pool: &SqlitePool,
    new: u8,
    url_configured: bool,
    queue_dir: &Path,
    actor: &str,
) -> Result<u8, ConsentError> {
    if new > 2 {
        return Err(ConsentError::NoSuchLevel(new));
    }
    if new > 0 && !url_configured {
        return Err(ConsentError::NoAddress);
    }
    let db = |e: sqlx::Error| ConsentError::Database(e.to_string());
    let before = level(pool).await.map_err(db)?;
    store::meta_set(pool, super::META_LEVEL, &new.to_string())
        .await
        .map_err(db)?;
    if new == 0 {
        super::queue::purge(queue_dir, None);
    } else if new < 2 {
        super::queue::purge(queue_dir, Some(2));
    }
    if before != new && (before == 0 || new == 0) {
        // Switched on or off: the next consent episode's first period starts when the loop
        // sees it on (or at the process's start), not at the last report of the one before.
        for key in [super::META_PERIOD_FROM, super::META_CONSENT_ON_AT] {
            store::meta_delete(pool, key).await.map_err(db)?;
        }
    }
    if before != new {
        let payload = serde_json::json!({ "from": before, "to": new }).to_string();
        audit_log::append(
            pool,
            AUDIT_ENTITY_TYPE,
            AUDIT_ENTITY_ID,
            EVENT_LEVEL_SET,
            Severity::Info,
            Some(actor),
            Some(&payload),
        )
        .await
        .map_err(db)?;
    }
    Ok(before)
}

/// The level in words.
pub fn level_words(level: u8) -> &'static str {
    match level {
        0 => "вимкнено — нічого не надсилається",
        1 => "статистика та помилки",
        _ => "статистика та помилки + розширена діагностика",
    }
}

/// `prro admin telemetry --config … [--level N]`: set the level (when given), then print the
/// state. Runs beside a serving gateway (its loop reads the level at every tick).
pub async fn run_cli(config: &Path, new: Option<u8>) -> anyhow::Result<String> {
    let cfg_text =
        std::fs::read_to_string(config).map_err(|e| anyhow::anyhow!("read config: {e}"))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let queue_dir = cfg.telemetry.queue_dir_for(&cfg.database.db_path);
    let result = async {
        let mut out = String::new();
        if let Some(new) = new {
            set_level(
                &pools.main,
                new,
                cfg.telemetry.url().is_some(),
                &queue_dir,
                "cli",
            )
            .await?;
        }
        let now = level(&pools.main).await?;
        let (id, _) = super::install_identity(&pools.main).await?;
        out.push_str(&format!("Надсилання розробнику: {}\n", level_words(now)));
        out.push_str(&format!("Ідентифікатор встановлення: {id}\n"));
        out.push_str(&format!(
            "Адреса збору: {}\n",
            cfg.telemetry
                .url()
                .map(crate::admin_ui::shown_address)
                .unwrap_or_else(|| "не вказано ([telemetry] url)".to_string())
        ));
        if now > 0 {
            let key = cfg.telemetry.enrollment_key.as_deref();
            let standing = super::admission::standing(&pools.main, key).await?;
            if let Some(words) = super::admission::words(standing) {
                out.push_str(&format!("Стан: {words}\n"));
            }
        }
        Ok::<String, anyhow::Error>(out)
    }
    .await;
    pools.secure.close().await;
    pools.main.close().await;
    result
}
