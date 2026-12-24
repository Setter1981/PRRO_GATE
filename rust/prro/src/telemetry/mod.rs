//! Statistics and error reports to the developer — opt-in, OFF by default.
//!
//! The wire contract is `prro_telemetry_contract` (shared with the collector). Two consent
//! levels ([`consent`]), both off by default, each changed on the fly from the admin page
//! ("Шлюз") or `prro admin telemetry`, each change audited:
//! * level 1 — "Статистика та помилки": counts, codes, states, the problem journal, the
//!   registers' fiscal numbers and a problem document's numbers, per register what its receipt
//!   header prints (the business's name and tax number — ЄДРПОУ or a sole proprietor's taxpayer
//!   number —, the shop's name and address), the moments of every offline session's stages
//!   ([`offline_sessions`]), its settings and the NUMBER of its cashiers, the gateway's own
//!   updates, process / host figures, crash locations, log call sites; NO receipt content, XML,
//!   cashier names or tax numbers, hostname or free text;
//! * level 2 — "Розширена діагностика" (needs level 1): adds the PROBLEM documents in full
//!   (`cases`), crash / log messages, companions' error texts, the hostname.
//!
//! No level ever carries keys, key passwords, key files, PIN hashes, the control-channel key,
//! the install secret or a config credential: the report is built from an explicit list of
//! typed fields ([`build`]), never by forwarding a row or a payload.
//!
//! Delivery ([`runner`]): a supervisor loop makes a report every `[telemetry]
//! interval_seconds`, soon after a new "our defect" problem and when a register's node mode
//! changes, keeps it in a bounded on-disk
//! queue ([`queue`]) and sends the queue oldest first with backoff, hard timeouts, a cap on
//! the answer, no redirects ([`send`]); a pulse every `pulse_seconds`, never queued. Nothing
//! runs without consent AND `[telemetry] url` (there is no default address); turning consent
//! off purges the queue. An installation without an enrollment key may have to wait for the
//! collector's admission, or be refused ([`admission`]). Nothing on the fiscal path reads or
//! waits on any of this.

pub mod admission;
pub mod build;
pub mod build_id;
pub mod companions;
pub mod consent;
pub mod crash;
pub mod logs;
pub mod offline_sessions;
pub mod queue;
pub mod runner;
pub mod send;
pub mod sysinfo;

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::sync::Notify;

use crate::config::TelemetryCfg;

/// This program's exact build, `0.1.0+16706dfe` ([`build_id`]; set by `build.rs`). Sent as
/// `build` in every pulse and report; the release version (`version`) stays the package's.
pub const BUILD: &str = env!("PRRO_BUILD_ID");
/// The target triple this program was built for (`x86_64-pc-windows-msvc`,
/// `i686-win7-windows-gnu`, …). Sent as `target` in every pulse and report.
pub const TARGET: &str = env!("PRRO_BUILD_TARGET");
/// What `prro --version` and `prro version` print after `prro `:
/// `0.1.0+16706dfe (x86_64-pc-windows-msvc)`.
pub const VERSION_LINE: &str = concat!(env!("PRRO_BUILD_ID"), " (", env!("PRRO_BUILD_TARGET"), ")");

/// `gateway_meta` keys.
pub const META_INSTALL_ID: &str = "install.id";
pub const META_INSTALL_SECRET: &str = "install.secret";
pub const META_LEVEL: &str = "telemetry.level";
pub const META_SEQ: &str = "telemetry.seq";
pub const META_DROPPED: &str = "telemetry.dropped";
/// Reports set aside since the installation began (the collector refused them: `queue`).
pub const META_SET_ASIDE: &str = "telemetry.set_aside";
pub const META_PROBLEMS_REV: &str = "telemetry.problems_rev";
pub const META_PERIOD_FROM: &str = "telemetry.period_from";
/// When the loop first saw consent on in this consent episode (RFC 3339): the first report's
/// period starts there. Both it and [`META_PERIOD_FROM`] are cleared when consent is switched
/// on or off ([`consent::set_level`]).
pub const META_CONSENT_ON_AT: &str = "telemetry.consent_on_at";
pub const META_STARTS: &str = "telemetry.starts";

/// What the admin page and the loop share: the settings, the queue folder, the wake signal.
#[derive(Clone)]
pub struct TelemetryHandle {
    pub cfg: TelemetryCfg,
    pub queue_dir: PathBuf,
    /// Woken to report soon (a new "our defect" problem, consent turned on).
    pub wake: Arc<Notify>,
    pub started_at: DateTime<Utc>,
    /// The main and secure database files (for their sizes).
    pub db_path: PathBuf,
    pub secure_db_path: PathBuf,
    /// Where companions' heartbeat files are read.
    pub companions_dir: PathBuf,
    /// Where crash records are written and read.
    pub crashes_dir: PathBuf,
    /// The registry in force — the cashiers' key end dates (`key_expires_in_days`) and how many
    /// cashiers a register has (`cashiers`).
    pub registry: Option<crate::runtime::bindings::RegistryHandle>,
    /// `[offline] emergency_regime` (`settings.offline_limits_lifted`).
    pub offline_limits_lifted: bool,
    /// The gateway asks for offline codes by itself (`[offline] auto_replenish_codes`;
    /// `settings.auto_code_request`).
    pub auto_code_request: bool,
}

impl TelemetryHandle {
    pub fn new(
        cfg: &crate::config::AppConfig,
        wake: Arc<Notify>,
        started_at: DateTime<Utc>,
    ) -> Self {
        let db_path = cfg.database.db_path.clone();
        Self {
            queue_dir: cfg.telemetry.queue_dir_for(&db_path),
            companions_dir: cfg
                .telemetry
                .companions_dir
                .clone()
                .unwrap_or_else(|| companions::default_dir(&db_path)),
            crashes_dir: crash::crashes_dir_for(&db_path),
            cfg: cfg.telemetry.clone(),
            wake,
            started_at,
            secure_db_path: cfg.database.secure_db_path.clone(),
            registry: None,
            offline_limits_lifted: cfg.offline.emergency_regime,
            auto_code_request: cfg.offline.auto_replenish().enabled,
            db_path,
        }
    }
}

impl TelemetryHandle {
    /// Read the cashiers' key end dates and their number from the registry in force.
    pub fn with_registry(mut self, registry: crate::runtime::bindings::RegistryHandle) -> Self {
        self.registry = Some(registry);
        self
    }
}

/// The installation's id and secret, made once (random, on this PC).
pub async fn install_identity(pool: &sqlx::SqlitePool) -> sqlx::Result<(String, String)> {
    let id = crate::problems::store::meta_init(
        pool,
        META_INSTALL_ID,
        &crate::admin_ui::security::random_token()[..32],
    )
    .await?;
    let secret = crate::problems::store::meta_init(
        pool,
        META_INSTALL_SECRET,
        &crate::admin_ui::security::random_token(),
    )
    .await?;
    Ok((id, secret))
}

/// RFC 3339 (UTC, seconds).
pub fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}
