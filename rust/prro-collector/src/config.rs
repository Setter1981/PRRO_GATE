//! The collector's configuration (one TOML file). Every key has a default; unknown keys are an
//! error (a typo must not silently fall back to a default). `deploy/collector.example.toml`
//! explains each key.

use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Where to listen. Loopback by default: the collector sits behind the site's web server.
    pub listen: String,
    /// A sub-path the web server forwards (`/collector`), or empty for a host name of its own.
    pub base_path: String,
    /// The SQLite file.
    pub database: PathBuf,
    /// Take the client address from `X-Real-IP` / `X-Forwarded-For` — only when the direct peer
    /// is a loopback address (the local web server).
    pub trust_proxy_headers: bool,
    /// The ONE header that carries the client's address behind the proxy (Cloudflare's tunnel:
    /// `CF-Connecting-IP`). Set: only it is read, and a request without it has no known address
    /// (never a fall-back to a header the caller may choose). Not set: `X-Real-IP`, then the
    /// last `X-Forwarded-For`.
    pub client_ip_header: Option<String>,
    pub advice: AdviceCfg,
    pub limits: Limits,
    pub admission: AdmissionCfg,
    pub retention: Retention,
    pub silence: SilenceCfg,
    pub alerts: AlertsCfg,
    pub telegram: TelegramCfg,
    pub ui: UiCfg,
    pub log: LogCfg,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8470".into(),
            base_path: String::new(),
            database: PathBuf::from("collector.sqlite"),
            trust_proxy_headers: true,
            client_ip_header: None,
            advice: AdviceCfg::default(),
            limits: Limits::default(),
            admission: AdmissionCfg::default(),
            retention: Retention::default(),
            silence: SilenceCfg::default(),
            alerts: AlertsCfg::default(),
            telegram: TelegramCfg::default(),
            ui: UiCfg::default(),
            log: LogCfg::default(),
        }
    }
}

/// The only thing the collector ever tells a gateway (advisory: shown, never acted on).
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AdviceCfg {
    pub latest_version: Option<String>,
    pub notice: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub max_pulse_bytes: usize,
    pub max_report_wire_bytes: usize,
    pub max_report_inflated_bytes: usize,
    pub max_case_bytes: usize,
    pub request_timeout_seconds: u64,
    /// The database's used size; above it raw reports and level-2 cases are evicted oldest
    /// first, and when only aggregates are left ingestion answers 503.
    pub db_max_bytes: u64,
    /// Below this much free space on the database's volume ingestion answers 503 and writes
    /// nothing.
    pub min_free_disk_bytes: u64,
    /// Bytes accepted per installation per UTC day (pulses + reports, as received).
    pub install_daily_bytes: u64,
    /// Requests per minute per client address (ingest and login), with a burst.
    pub ip_requests_per_minute: u32,
    pub ip_burst: u32,
    /// All level-2 cases together.
    pub cases_max_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pulse_bytes: 4 * 1024,
            max_report_wire_bytes: 1024 * 1024,
            max_report_inflated_bytes: 8 * 1024 * 1024,
            max_case_bytes: 256 * 1024,
            request_timeout_seconds: 30,
            db_max_bytes: 2 * 1024 * 1024 * 1024,
            min_free_disk_bytes: 5 * 1024 * 1024 * 1024,
            install_daily_bytes: 64 * 1024 * 1024,
            ip_requests_per_minute: 60,
            ip_burst: 120,
            cases_max_bytes: 256 * 1024 * 1024,
        }
    }
}

/// New installations without an enrollment key ([`crate::admission`]). An installation that the
/// list of clients admits is held back by none of these.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AdmissionCfg {
    /// Cards waiting at once (the refused ones are not counted); above it a new one gets 429.
    pub max_waiting: u32,
    /// New cards per hour from all addresses together — the real protection.
    pub new_per_hour: u32,
    /// New cards per hour from one known address — the weaker limit: addresses are cheap, and
    /// behind a wrongly named proxy header the caller chooses his.
    pub new_per_address_per_hour: u32,
    /// A card with more registers than this is refused.
    pub max_registers: u32,
}

impl Default for AdmissionCfg {
    fn default() -> Self {
        Self {
            max_waiting: 500,
            new_per_hour: 60,
            new_per_address_per_hour: 10,
            max_registers: 32,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Retention {
    pub raw_reports_days: i64,
    pub cases_days: i64,
    /// The (install, seq) receipts that make reports idempotent.
    pub receipts_days: i64,
    /// Pulse events, crash events, user reports, the hourly bitmap, the alerts log, the
    /// companions' daily counters, the midnight open-shift snapshots.
    pub events_days: i64,
    /// A waiting installation's card not seen for this long (a refused one stays).
    pub waiting_days: i64,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            raw_reports_days: 30,
            cases_days: 90,
            receipts_days: 120,
            events_days: 180,
            waiting_days: 30,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SilenceCfg {
    /// No pulse for this long, and the last one was not `stopping` → "silent".
    pub silent_after_minutes: i64,
    /// "Did not come up": no pulse by the usual start hour + this.
    pub did_not_come_up_grace_minutes: i64,
    /// Fewer worked days than this in the last 7 → too little history to expect a start.
    pub min_worked_days: u32,
    /// Defaults for a new installation (each can be changed on its page).
    pub default_time_zone: String,
    pub default_quiet_from: String,
    pub default_quiet_to: String,
    pub monitor_interval_seconds: u64,
    /// A PC whose pulses arrive but whose newest report is older than this is "reports
    /// stalled" (yellow; one alert when it begins, one line when it ends); a PC's health from
    /// a report older than this is shown "as of" that report; the midnight snapshot takes a
    /// shift state this old as unknown. Default: the larger of 3 report intervals (the
    /// gateway's default, [`GATEWAY_REPORT_INTERVAL_MINUTES`]) and 2 hours.
    pub reports_stalled_after_minutes: i64,
}

/// The gateway's default report interval (`[telemetry] interval_seconds`, 900 s — the
/// contract's "every 15 min").
pub const GATEWAY_REPORT_INTERVAL_MINUTES: i64 = 15;

impl Default for SilenceCfg {
    fn default() -> Self {
        Self {
            silent_after_minutes: 30,
            did_not_come_up_grace_minutes: 60,
            min_worked_days: 3,
            default_time_zone: "Europe/Kyiv".into(),
            default_quiet_from: "22:00".into(),
            default_quiet_to: "07:00".into(),
            monitor_interval_seconds: 60,
            reports_stalled_after_minutes: (3 * GATEWAY_REPORT_INTERVAL_MINUTES).max(120),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AlertsCfg {
    /// A register in STOP_MODE / BLOCKED longer than this.
    pub stopped_register_minutes: i64,
    /// The database's used size above this share of `db_max_bytes`, or free disk below
    /// `min_free_disk_bytes` × (1 + this margin), → "quota close".
    pub quota_warn_percent: u64,
    /// The morning report's hour («ранкове зведення»), in `time_zone` — the key keeps the name
    /// of the daily digest it replaces, and its meaning.
    pub digest_hour: u32,
    /// Send the morning report.
    pub morning_report: bool,
    /// The evening report's hour («вечірнє зведення»), in `time_zone`.
    pub evening_report_hour: u32,
    /// Send the evening report.
    pub evening_report: bool,
    /// The shops' time zone: the day every daily figure belongs to (documents, codes, the
    /// companions' counters, problem occurrences — rows stored before this rule keep their UTC
    /// day), the reports' days and hours, the midnight of the open-shift snapshot, and the
    /// times shown on the pages.
    pub time_zone: String,
}

impl Default for AlertsCfg {
    fn default() -> Self {
        Self {
            stopped_register_minutes: 15,
            quota_warn_percent: 85,
            digest_hour: 9,
            morning_report: true,
            evening_report_hour: 21,
            evening_report: true,
            time_zone: "Europe/Kyiv".into(),
        }
    }
}

/// Telegram's Bot API. The token is never logged or shown (not even by `Debug`).
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TelegramCfg {
    pub bot_token: Option<String>,
    pub chat_id: Option<String>,
    pub api_base: String,
    pub max_messages_per_hour: u32,
    pub flush_interval_seconds: u64,
    pub timeout_seconds: u64,
}

impl Default for TelegramCfg {
    fn default() -> Self {
        Self {
            bot_token: None,
            chat_id: None,
            api_base: "https://api.telegram.org".into(),
            max_messages_per_hour: 20,
            flush_interval_seconds: 30,
            timeout_seconds: 10,
        }
    }
}

impl TelegramCfg {
    pub fn enabled(&self) -> bool {
        self.bot_token.as_deref().is_some_and(|t| !t.is_empty())
            && self.chat_id.as_deref().is_some_and(|c| !c.is_empty())
    }
}

impl std::fmt::Debug for TelegramCfg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramCfg")
            .field("bot_token", &self.bot_token.as_ref().map(|_| "<set>"))
            .field("chat_id", &self.chat_id.as_ref().map(|_| "<set>"))
            .field("api_base", &self.api_base)
            .finish()
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UiCfg {
    /// `prro-collector hash-password` output. No hash → the pages are closed.
    pub password_hash: Option<String>,
    pub session_hours: i64,
    pub lockout_failures: u32,
    pub lockout_minutes: i64,
    /// `Secure` on the session cookie (the site serves HTTPS).
    pub cookie_secure: bool,
}

impl Default for UiCfg {
    fn default() -> Self {
        Self {
            password_hash: None,
            session_hours: 12,
            lockout_failures: 5,
            lockout_minutes: 15,
            cookie_secure: true,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LogCfg {
    /// A file (rotated) — or nothing for standard error (journald under systemd).
    pub file: Option<PathBuf>,
    pub max_file_bytes: u64,
    /// Rotated files kept besides the current one: the total is capped at
    /// `max_file_bytes × (keep_files + 1)`.
    pub keep_files: u32,
    /// `error`, `warn`, `info`, `debug`.
    pub level: String,
}

impl Default for LogCfg {
    fn default() -> Self {
        Self {
            file: None,
            max_file_bytes: 10 * 1024 * 1024,
            keep_files: 4,
            level: "info".into(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("config {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let mut cfg: Config = toml::from_str(text).map_err(|e| anyhow::anyhow!("config: {e}"))?;
        cfg.base_path = normalize_base(&cfg.base_path);
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> anyhow::Result<()> {
        for tz in [&self.silence.default_time_zone, &self.alerts.time_zone] {
            tz.parse::<chrono_tz::Tz>()
                .map_err(|_| anyhow::anyhow!("config: unknown time zone {tz:?}"))?;
        }
        for hm in [
            &self.silence.default_quiet_from,
            &self.silence.default_quiet_to,
        ] {
            crate::silence::parse_hm(hm)
                .ok_or_else(|| anyhow::anyhow!("config: {hm:?} is not HH:MM"))?;
        }
        if let Some(h) = &self.client_ip_header {
            anyhow::ensure!(
                axum::http::HeaderName::from_bytes(h.as_bytes()).is_ok(),
                "config: client_ip_header {h:?} is not a header name"
            );
        }
        anyhow::ensure!(self.alerts.digest_hour < 24, "config: digest_hour 0..23");
        anyhow::ensure!(
            self.alerts.evening_report_hour < 24,
            "config: evening_report_hour 0..23"
        );
        anyhow::ensure!(
            self.limits.max_report_inflated_bytes >= self.limits.max_report_wire_bytes,
            "config: max_report_inflated_bytes below max_report_wire_bytes"
        );
        anyhow::ensure!(
            self.silence.reports_stalled_after_minutes >= 1,
            "config: reports_stalled_after_minutes at least 1"
        );
        Ok(())
    }
}

/// `""`, `"/"` → `""`; `"collector/"` → `"/collector"`.
pub fn normalize_base(s: &str) -> String {
    let t = s.trim().trim_matches('/');
    if t.is_empty() {
        String::new()
    } else {
        format!("/{t}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_parses_with_the_defaults() {
        let c = Config::parse(include_str!("../deploy/collector.example.toml")).unwrap();
        let d = Config::default();
        assert_eq!(c.listen, d.listen);
        assert_eq!(c.limits.db_max_bytes, d.limits.db_max_bytes);
        assert_eq!(c.limits.min_free_disk_bytes, d.limits.min_free_disk_bytes);
        assert_eq!(c.retention.cases_days, d.retention.cases_days);
        assert_eq!(c.retention.waiting_days, d.retention.waiting_days);
        assert_eq!(c.client_ip_header, d.client_ip_header);
        let admission = |a: &AdmissionCfg| {
            (
                a.max_waiting,
                a.new_per_hour,
                a.new_per_address_per_hour,
                a.max_registers,
            )
        };
        assert_eq!(admission(&c.admission), admission(&d.admission));
        assert_eq!(admission(&d.admission), (500, 60, 10, 32));
    }

    #[test]
    fn the_client_address_header_is_a_header_name_or_the_config_is_refused() {
        let c = Config::parse("client_ip_header = \"CF-Connecting-IP\"").unwrap();
        assert_eq!(c.client_ip_header.as_deref(), Some("CF-Connecting-IP"));
        for bad in ["", "CF Connecting IP", "X-Real-IP:"] {
            assert!(
                Config::parse(&format!("client_ip_header = \"{bad}\"")).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn defaults_and_typos() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.listen, "127.0.0.1:8470");
        assert_eq!(c.limits.db_max_bytes, 2 << 30);
        assert_eq!(c.limits.min_free_disk_bytes, 5 << 30);
        assert!(Config::parse("lisen = \"x\"").is_err());
        let c = Config::parse("base_path = \"collector/\"").unwrap();
        assert_eq!(c.base_path, "/collector");
        let c = Config::parse("[telegram]\nbot_token = \"123:SECRET\"\nchat_id = \"-1\"").unwrap();
        assert!(!format!("{:?}", c.telegram).contains("SECRET"));
        assert!(Config::parse("[silence]\ndefault_time_zone = \"Mars/Base\"").is_err());
    }

    #[test]
    fn digest_hour_alone_still_sets_the_morning_report_and_the_evening_one_has_its_own() {
        let d = Config::parse("").unwrap().alerts;
        assert_eq!(
            (
                d.digest_hour,
                d.morning_report,
                d.evening_report_hour,
                d.evening_report
            ),
            (9, true, 21, true)
        );
        let old = Config::parse("[alerts]\ndigest_hour = 8").unwrap().alerts;
        assert_eq!(
            (
                old.digest_hour,
                old.morning_report,
                old.evening_report_hour,
                old.evening_report
            ),
            (8, true, 21, true)
        );
        let off = Config::parse(
            "[alerts]\nmorning_report = false\nevening_report = false\nevening_report_hour = 20",
        )
        .unwrap()
        .alerts;
        assert_eq!(
            (
                off.morning_report,
                off.evening_report,
                off.evening_report_hour
            ),
            (false, false, 20)
        );
        assert!(Config::parse("[alerts]\nevening_report_hour = 24").is_err());
        assert!(
            Config::parse("[alerts]\nevening_hour = 20").is_err(),
            "a typo is an error"
        );
    }
}
