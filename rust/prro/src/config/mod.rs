//! AppConfig — TOML, env, CLI overrides.
//!
//! M1 carries only the fields needed to open the DB pool and stub admin_ui;
//! M2+ adds crypto, transports, listen addresses for ingress shells, etc.

use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub app_name: String,
    pub version: String,
    pub database: DatabaseCfg,
    pub admin_ui: AdminUiCfg,
    /// M3b W8 — return-online detection probe + future offline-sync
    /// settings.  Optional in TOML for back-compat with existing
    /// config files that predate W8.
    #[serde(default)]
    pub offline: OfflineCfg,
    /// W4-Z0 piece 9 + audit Round-2 (2026-05-27) — per-listener
    /// ingress config: each `ListenerCfg` carries `(type, port,
    /// driver_id, fn)`.  The listener stamps `(driver_id, fn)`
    /// onto incoming canonical commands via
    /// `to_canonical_fiscal_command_with_context` (see
    /// `runtime/ingress/dto.rs`).  Optional + default = empty Vec
    /// for back-compat with existing M1-M3b configs that have no
    /// HTTP ingress yet; live wiring lands in W4 supervisor.
    #[serde(default)]
    pub listeners: Vec<ListenerCfg>,

    /// What the ingress accepts on every listener of this gateway. Optional; the default
    /// accepts the one source it always did.
    #[serde(default)]
    pub ingress: IngressCfg,

    /// RS-1 (2026-05-30) — runtime supervisor (composition root + boot
    /// reconcile + drain/probe loops).  Optional + default-disabled:
    /// existing M1-M3b configs with no `[supervisor]` section parse
    /// unchanged and the binary stays M1-idle.  Turning it on is an
    /// explicit config flip; rollback is the reverse flip, never a code
    /// revert.
    #[serde(default)]
    pub supervisor: SupervisorCfg,

    /// RS-4 (audit pass-2, item 4) — production backup / retention.  Optional +
    /// default-enabled: existing configs with no `[backup]` section get hourly
    /// snapshots of both DB files with sane retention once the supervisor runs.
    #[serde(default)]
    pub backup: BackupCfg,

    /// The service's control channel (`runtime::control`): how a ledger-changing `prro admin`
    /// command is run by the RUNNING service instead of writing the database beside it.
    /// Optional; on by default on an OS-chosen loopback port.
    #[serde(default)]
    pub control: ControlCfg,

    /// This PC's clock against the tax service's (`runtime::clock_check`). Optional; on by
    /// default — but it asks nothing until `[supervisor.dps] command_url` is set.
    #[serde(default)]
    pub clock_check: ClockCheckCfg,

    /// Does the tax service still hold each register (`services::registration_check`). Optional;
    /// it cannot be turned off, only asked less often.
    #[serde(default)]
    pub registration: RegistrationCfg,

    /// The problem journal (`problems`): what went wrong on this gateway. Optional; on by
    /// default — it only reads the ledger and writes its own table.
    #[serde(default)]
    pub problems: ProblemsCfg,

    /// Statistics and error reports to the developer (`telemetry`). Optional. Nothing is ever
    /// sent unless the operator turns it on (admin page / `prro admin telemetry`) AND `url` is
    /// set here — there is no default address.
    #[serde(default)]
    pub telemetry: TelemetryCfg,

    /// Self-update (`update`). Optional; OFF by default. Only a release signed by a key
    /// compiled into the binary (`update::manifest::RELEASE_PUBLIC_KEYS`) is installed.
    #[serde(default)]
    pub updates: UpdatesCfg,
}

/// `[problems]` — the problem journal (`problems`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ProblemsCfg {
    pub enabled: bool,
    /// How often the journal looks (seconds). Raw — read [`ProblemsCfg::clamped`].
    pub interval_seconds: u64,
    /// A document resting in a non-terminal state longer than this is a problem (minutes).
    pub doc_stuck_minutes: u64,
    /// A register in STOP_MODE / BLOCKED / CRYPTO_DEGRADED / GOING_* longer than this (minutes).
    pub mode_stuck_minutes: u64,
    /// A document held for the operator's decision longer than this (minutes).
    pub held_minutes: u64,
    /// The gateway's memory (resident) above this is a problem (MB). Default 1024: the gateway
    /// lives in tens of megabytes; a gigabyte on an 8 GB shop PC is a leak, not load.
    pub memory_mb: u64,
    /// Memory grown by more than this percent over 24 h is a problem. Counted only from the
    /// gateway's 24th hour after a start on: it warms up over its first hours (seen: 21 MB just
    /// started, 32 MB warm), so the problem is possible from the 47th hour after a start (an
    /// update too) on. Default 50: half again in a day of a warmed-up service is a leak.
    pub memory_growth_percent: u64,
    /// Free space on the data disk below this is a problem (GB). Default 2: the databases grow
    /// by megabytes a day, but backups and Windows updates need room, and a full disk stops
    /// every write — a sale included.
    pub disk_free_min_gb: u64,
    /// A main database larger than this is a problem (GB). Default 4: years of a busy register
    /// stay far below; a few GB means something writes what it should not.
    pub db_max_gb: u64,
}

/// One minute: the journal reads only new audit rows (by id) and a few indexed counts.
pub const DEFAULT_PROBLEMS_INTERVAL_SECONDS: u64 = 60;
/// 30 minutes. A sale finishes in seconds; a retry-parked or awaiting-receipt document is moved
/// by the drain / convergence loops within a few of their ticks (minutes). Half an hour in a
/// non-terminal state is no slow network any more but a document nothing is moving.
pub const DEFAULT_DOC_STUCK_MINUTES: u64 = 30;
/// 10 minutes. GOING_OFFLINE / GOING_ONLINE are passages of seconds; STOP_MODE and BLOCKED are
/// audited when they begin — ten minutes later they still need the operator, so they are kept
/// in the journal as "still there"; the return-online probe runs every few minutes.
pub const DEFAULT_MODE_STUCK_MINUTES: u64 = 10;
/// 60 minutes. A held document waits for the held-evidence probe (minutes) and then for the
/// operator's decision; an hour unresolved means nobody has looked at it.
pub const DEFAULT_HELD_MINUTES: u64 = 60;

impl Default for ProblemsCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: DEFAULT_PROBLEMS_INTERVAL_SECONDS,
            doc_stuck_minutes: DEFAULT_DOC_STUCK_MINUTES,
            mode_stuck_minutes: DEFAULT_MODE_STUCK_MINUTES,
            held_minutes: DEFAULT_HELD_MINUTES,
            memory_mb: 1024,
            memory_growth_percent: 50,
            disk_free_min_gb: 2,
            db_max_gb: 4,
        }
    }
}

/// `[updates]` — self-update (`update`, `docs/operations/self-update.md`).
///
/// Nothing here can switch the signature check off: a manifest is installed only when it is
/// signed by a release key compiled into the binary.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UpdatesCfg {
    /// Master switch. `false` (the default): the update loop is not started and nothing is
    /// fetched; the operator's `status` still answers.
    pub enabled: bool,
    /// Where the release manifest is (`http://` or `https://`); its signature is at the same
    /// address plus `.sig`. NO default: an update source is only what the config names.
    pub manifest_url: Option<String>,
    /// How often the source is asked (seconds; clamped to 60 s … 1 day).
    pub check_interval_secs: u64,
    /// Where packages are downloaded and the pre-update backups kept. Default: `updates`
    /// beside the main database.
    pub staging_dir: Option<PathBuf>,
    /// How the service hands over to the new program after the swap: `respawn` (start it
    /// with the same arguments, then exit — a console or a scheduled-task start) or `exit`
    /// (exit with code 75 for a service manager that starts the program again, e.g. systemd
    /// `Restart=on-failure`). The Windows service always starts itself again through the
    /// service manager.
    pub restart: RestartMode,
    /// How long the new program's pre-flight may take (seconds).
    pub preflight_timeout_secs: u64,
    /// How long the loop waits for work in flight to finish before it postpones to the next
    /// check (seconds).
    pub quiet_wait_secs: u64,
    /// A NORMAL release that found no moment with every shift closed for this many days —
    /// counted from when this gateway first saw a release pending — installs from then on as
    /// an urgent one does (at the first moment nothing is in flight, shift open or not).
    /// Default [`ESCALATE_AFTER_DAYS`]; `0` — never.
    pub escalate_after_days: u32,
    /// The channels the developer's collector may move this gateway's updates to, by its answer
    /// to a report (`update::channel`): names, or the one word `any`. An empty list — never. It
    /// binds the collector only, not a person at this PC.
    ///
    /// Default `any` — until the mass pilots are finished, then reviewed (the operator,
    /// 2026-12-22): tightening it is a change of [`COLLECTOR_CHANNELS`].
    pub collector_channels: Vec<String>,
}

/// [`UpdatesCfg::collector_channels`]'s default: any channel — until the mass pilots are finished,
/// then reviewed.
pub const COLLECTOR_CHANNELS: &[&str] = &["any"];

/// [`UpdatesCfg::escalate_after_days`]'s default: three days.
pub const ESCALATE_AFTER_DAYS: u32 = 3;

/// [`UpdatesCfg::restart`].
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RestartMode {
    Respawn,
    Exit,
}

impl Default for UpdatesCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            manifest_url: None,
            check_interval_secs: 900,
            staging_dir: None,
            restart: RestartMode::Respawn,
            preflight_timeout_secs: 180,
            quiet_wait_secs: 60,
            escalate_after_days: ESCALATE_AFTER_DAYS,
            collector_channels: COLLECTOR_CHANNELS.iter().map(|c| c.to_string()).collect(),
        }
    }
}

impl ProblemsCfg {
    /// Every value within its bounds: (interval s, doc min, mode min, held min, was_clamped).
    pub fn clamped(&self) -> (u64, u64, u64, u64, bool) {
        let i = self.interval_seconds.clamp(15, 3600);
        let d = self.doc_stuck_minutes.clamp(5, 1440);
        let m = self.mode_stuck_minutes.clamp(2, 1440);
        let h = self.held_minutes.clamp(5, 10_080);
        let clamped = i != self.interval_seconds
            || d != self.doc_stuck_minutes
            || m != self.mode_stuck_minutes
            || h != self.held_minutes;
        (i, d, m, h, clamped)
    }
}

/// `[telemetry]` — reports to the developer's collector (`telemetry`). OFF unless the operator
/// consents; the address has NO default.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TelemetryCfg {
    /// The collector's base address (`https://…`, else refused — [`Self::refuse_plain_http`]);
    /// reports go to `{url}/v1/reports`. None — the consent cannot be turned on.
    pub url: Option<String>,
    /// How often a report is made (seconds), 300..=86400.
    pub interval_seconds: u64,
    /// The most reports kept while the collector cannot be reached; the oldest is dropped.
    pub queue_max_reports: u64,
    /// The most bytes kept in the queue; the oldest report is dropped.
    pub queue_max_bytes: u64,
    /// The longest a whole delivery may take (seconds), 2..=30.
    pub timeout_seconds: u64,
    /// The most of the collector's answer that is read.
    pub max_response_bytes: u64,
    /// Extended diagnostics: the most bytes of one case (a document and its neighbour).
    pub max_case_bytes: u64,
    /// Extended diagnostics: the most cases in one report.
    pub max_cases_per_report: u64,
    /// Where the queue is kept; default `<db_path>.telemetry` beside the main database.
    pub queue_dir: Option<PathBuf>,
    /// How often a pulse is sent (seconds), 60..=3600.
    pub pulse_seconds: u64,
    /// Where related services' heartbeat files (`*.heartbeat.json`) are read; default a
    /// `companions` folder beside the main database.
    pub companions_dir: Option<PathBuf>,
    /// A key the collector issued, sent as `X-Prro-Enrollment`; never shown, logged or put in
    /// a body.
    pub enrollment_key: Option<String>,
}

impl Default for TelemetryCfg {
    fn default() -> Self {
        Self {
            url: None,
            interval_seconds: 900,
            queue_max_reports: 200,
            queue_max_bytes: 4 * 1024 * 1024,
            timeout_seconds: 10,
            max_response_bytes: 64 * 1024,
            max_case_bytes: 256 * 1024,
            max_cases_per_report: 5,
            queue_dir: None,
            pulse_seconds: 300,
            companions_dir: None,
            enrollment_key: None,
        }
    }
}

impl TelemetryCfg {
    /// The address, when one is configured (blank counts as none).
    pub fn url(&self) -> Option<&str> {
        self.url.as_deref().map(str::trim).filter(|u| !u.is_empty())
    }

    /// Refuse a collector's address that is not `https://…`: the reports, the enrollment key and
    /// the collector's answer would pass the network in the open, for anybody to read and to
    /// change. Plain `http://` only to this computer. The error does not repeat the address.
    pub fn refuse_plain_http(&self) -> anyhow::Result<()> {
        let Some(url) = self.url() else {
            return Ok(());
        };
        let uri = url.parse::<axum::http::Uri>().ok();
        let host = uri.as_ref().and_then(|u| u.host()).unwrap_or_default();
        let ip = host.trim_start_matches('[').trim_end_matches(']');
        let this_computer = host.eq_ignore_ascii_case("localhost")
            || ip
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        match uri.as_ref().and_then(|u| u.scheme_str()) {
            Some("https") if !host.is_empty() => Ok(()),
            Some("http") if this_computer => Ok(()),
            _ => anyhow::bail!(
                "[telemetry] url is not an https address: the reports and the collector's answers \
                 would pass the network unprotected — write it as `https://<the collector's \
                 host>` (plain `http://` is accepted only for a collector on this computer), or \
                 remove the line"
            ),
        }
    }

    pub fn clamped_interval_seconds(&self) -> u64 {
        self.interval_seconds.clamp(300, 86_400)
    }

    pub fn clamped_timeout_seconds(&self) -> u64 {
        self.timeout_seconds.clamp(2, 30)
    }

    pub fn clamped_pulse_seconds(&self) -> u64 {
        self.pulse_seconds.clamp(60, 3600)
    }

    /// The queue folder for the main database at `db_path`.
    pub fn queue_dir_for(&self, db_path: &std::path::Path) -> PathBuf {
        if let Some(dir) = self.queue_dir.as_ref() {
            return dir.clone();
        }
        let mut name = db_path.as_os_str().to_os_string();
        name.push(".telemetry");
        PathBuf::from(name)
    }
}

impl UpdatesCfg {
    /// `check_interval_secs` clamped to 60 s … 1 day.
    pub fn clamped_check_interval_secs(&self) -> u64 {
        self.check_interval_secs.clamp(60, 86_400)
    }

    /// May the collector move this gateway's updates to `channel`?
    pub fn collector_may_choose(&self, channel: &str) -> bool {
        self.collector_channels
            .iter()
            .any(|c| c == "any" || c == channel)
    }

    /// Refuse an update source whose address carries a user name or a password: the address
    /// is logged and shown. The error names the setting and does not repeat the address.
    pub fn refuse_credentials(&self) -> anyhow::Result<()> {
        if self
            .manifest_url
            .as_deref()
            .is_some_and(carries_credentials)
        {
            anyhow::bail!(
                "[updates] manifest_url carries a user name or password (`user@` or \
                 `user:password@` before the host); the update source's address is logged and \
                 shown, so it may hold no secret — remove that part"
            );
        }
        Ok(())
    }

    /// The staging directory: the configured one, or `updates` beside the main database.
    pub fn staging_dir_for(&self, db_path: &std::path::Path) -> PathBuf {
        match &self.staging_dir {
            Some(dir) => dir.clone(),
            None => db_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join("updates"))
                .unwrap_or_else(|| PathBuf::from("updates")),
        }
    }
}

/// `[control]` — the service's control channel (`runtime::control`).
///
/// **On by default**, on `127.0.0.1:0` (the system picks a free port; the service writes it,
/// with a fresh key, next to the database). Why on: without it a ledger-changing `prro admin`
/// command can only refuse while the service runs, and the operator's rule is that those
/// commands work without stopping the service. Why that is safe: the channel answers on this
/// computer only (a non-loopback address refuses the start), only to a caller holding the key,
/// and the key file is as private as the database itself — whoever can read it can already
/// write the database. Port 0 cannot collide with anything, so turning it on cannot stop a
/// service from starting. With `enabled = false` those commands refuse while the service runs
/// (nothing is changed) and run as before when it is stopped.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ControlCfg {
    pub enabled: bool,
    /// `IP:port`, loopback only; port 0 — the system chooses.
    pub listen: String,
}

impl Default for ControlCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: "127.0.0.1:0".to_string(),
        }
    }
}

/// Per-listener ingress config.  W4-Z0 piece 9 architectural pin —
/// each port serves ONE `(driver_id, fn)` pair.  Multiple listeners
/// of the same `driver_id` may bind to different FNs on different
/// ports (e.g. 2 Maria emulators for 2 FNs).
///
/// `type` (renamed `kind` to avoid Rust keyword clash) selects the
/// protocol shell that parses the wire DTO before handing off to
/// `to_canonical_fiscal_command_with_context`.
///
/// Audit Round-3 (2026-05-27): typed enum so YAML typos
/// (`type = "maria304"` missing `_tcp`) fail-fast at config parse
/// time rather than at supervisor startup.
///
/// `driver_id` MUST be non-empty / non-whitespace per
/// `DriverId::new` validation.  `fn` MUST exist in
/// `fiscal_number_config` (validated at supervisor startup, not
/// here at parse time — same boundary as `BindingsRegistry`).
#[derive(Debug, Clone, Deserialize)]
pub struct ListenerCfg {
    #[serde(rename = "type")]
    pub kind: ListenerKind,
    pub port: u16,
    pub driver_id: String,
    #[serde(rename = "fn")]
    pub fiscal_number: String,

    /// RS-2 D2 (loopback-only pilot) — **host** the ingress listener
    /// binds to (the `port` is the field above; this is host-only).
    /// Defaults to `127.0.0.1`.  For a `RestHttp` listener this is
    /// validated fail-closed at supervisor startup
    /// ([`validate_rs2_loopback_binds`]): it must parse as a
    /// [`std::net::IpAddr`] (hostnames like `localhost` are rejected)
    /// and be a loopback address.  `0.0.0.0` / `::` are
    /// `UNSPECIFIED` (all-interfaces), NOT loopback, and are refused:
    /// a register's setting widens the bind
    /// (`runtime::page_listeners::bind_address`), not this address.
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
}

fn default_listen_addr() -> String {
    "127.0.0.1".to_string()
}

/// The longest source name (`[ingress] sources`), in characters.
pub const MAX_SOURCE_NAME_CHARS: usize = 32;

/// `[ingress]` — what every listener accepts.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct IngressCfg {
    /// The names a register program may post under (`POST /v1/ingress/<name>`); any other is
    /// `404 UNKNOWN_SOURCE`. A name is a label: every listed source speaks the same canonical
    /// payload, the register and the driver come from the listener, and the name is not stored
    /// — only the service's own log lines carry it. List a program only when it reads an answer
    /// without a `fiscal_id` (an offline receipt has none): one that needs it would take an
    /// issued offline receipt for a failure.
    pub sources: Vec<String>,
}

impl Default for IngressCfg {
    fn default() -> Self {
        Self {
            sources: vec!["webcheck".to_string()],
        }
    }
}

impl IngressCfg {
    /// A source name is a path segment: 1 to [`MAX_SOURCE_NAME_CHARS`] of `a-z`, `0-9`, `-`,
    /// `_`. Anything else could never be posted to as written, and an empty list would refuse
    /// every receipt: both are refused when the config is read.
    pub fn refuse_bad_sources(&self) -> anyhow::Result<()> {
        if self.sources.is_empty() {
            anyhow::bail!(
                "[ingress] sources is empty: every receipt would be refused — name at least one \
                 source, or leave the setting out"
            );
        }
        for name in &self.sources {
            let fits = (1..=MAX_SOURCE_NAME_CHARS).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b));
            if !fits {
                anyhow::bail!(
                    "[ingress] sources: {name:?} is not a source name — lower-case Latin letters, \
                     digits, `-` and `_`, 1 to {MAX_SOURCE_NAME_CHARS} characters"
                );
            }
        }
        Ok(())
    }

    pub fn accepts(&self, source: &str) -> bool {
        self.sources.iter().any(|s| s == source)
    }
}

/// RS-2 D2 — error from binding-address validation of a `RestHttp`
/// listener under the loopback-only pilot policy.
#[derive(Debug, thiserror::Error)]
pub enum ListenerBindError {
    /// `listen_addr` does not parse as an `IpAddr` — hostnames
    /// (`localhost`) and garbage are rejected fail-closed so the
    /// loopback classification can never be fooled by a name that
    /// resolves off-host.
    #[error(
        "RS-2 RestHttp listener for fn {fiscal_number}: listen_addr {listen_addr:?} is not a \
         valid IP address (hostnames are rejected fail-closed — use 127.0.0.1)"
    )]
    UnparseableAddr {
        fiscal_number: String,
        listen_addr: String,
    },

    /// The bind address parses but is not loopback (`0.0.0.0`, `::`,
    /// or any routable IP).  Whether a listener answers other computers is
    /// a setting of its register, which goes with the callers' keys
    /// (`runtime::page_listeners::bind_address`), never an address here.
    #[error(
        "RS-2 RestHttp listener for fn {fiscal_number}: bind {ip} is non-loopback; write \
         127.0.0.1 — answering other computers is turned on per register, with callers' keys: \
         `prro admin set-network`"
    )]
    NonLoopbackBind {
        fiscal_number: String,
        ip: std::net::IpAddr,
    },
}

impl ListenerCfg {
    /// Parse [`listen_addr`](Self::listen_addr) as an [`IpAddr`].
    /// Fail-closed: a hostname (`localhost`) or garbage does NOT parse
    /// and surfaces as [`ListenerBindError::UnparseableAddr`] — we never
    /// fall back to a string compare that could mis-classify `::1` /
    /// `localhost` / `0.0.0.0`.
    ///
    /// [`IpAddr`]: std::net::IpAddr
    pub fn bind_ip(&self) -> Result<std::net::IpAddr, ListenerBindError> {
        self.listen_addr.parse::<std::net::IpAddr>().map_err(|_| {
            ListenerBindError::UnparseableAddr {
                fiscal_number: self.fiscal_number.clone(),
                listen_addr: self.listen_addr.clone(),
            }
        })
    }
}

/// RS-2 D2 (loopback-only pilot) fail-closed guard — every `RestHttp`
/// listener MUST bind a loopback address.  Run at supervisor startup
/// (alongside `BindingsRegistry::build_from_db`, §0.4 CF3) BEFORE any
/// listener binds.  Non-`RestHttp` listeners (the legacy Maria/XML-RPC
/// TCP shells) are out of RS-2 scope and not checked here.
///
/// `IpAddr::is_loopback()` is the classifier: true for `127.0.0.0/8` +
/// `::1`; false for `0.0.0.0` / `::` (`UNSPECIFIED`, all-interfaces) —
/// the footgun is correctly refused.
pub fn validate_rs2_loopback_binds(listeners: &[ListenerCfg]) -> Result<(), ListenerBindError> {
    for l in listeners {
        if l.kind != ListenerKind::RestHttp {
            continue;
        }
        let ip = l.bind_ip()?;
        if !ip.is_loopback() {
            return Err(ListenerBindError::NonLoopbackBind {
                fiscal_number: l.fiscal_number.clone(),
                ip,
            });
        }
    }
    Ok(())
}

/// Listener protocol shell selector.  `#[serde(rename_all = "snake_case")]`
/// matches the YAML form (e.g., `type = "maria304_tcp"`).  Unknown
/// values fail-fast at TOML parse time with a clear serde error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenerKind {
    /// Legacy maria304 wire-protocol TCP shell.
    Maria304Tcp,
    /// XML-RPC shell for WebCheck-compatible drivers.
    WebcheckXmlrpc,
    /// M4 HTTP ingress (axum router).
    RestHttp,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseCfg {
    pub db_path: PathBuf,

    /// W2 / HIGH-AUDIT-01 — physical path to the **secure** SQLite
    /// database holding only the `operators` table (cashier EDS-key
    /// registry).  Hard isolation from `db_path`: separate file,
    /// separate pool, separate migrations dir (`migrations_secure/`),
    /// chmod 0o600 enforced at open time.
    ///
    /// **No default** — fail-closed.  Operators must explicitly choose
    /// a path so the secure DB never accidentally lands inside the
    /// main DB's directory or under a world-readable tree.  Existing
    /// configs predating W2 will fail to parse until updated; this is
    /// intentional per the external architectural audit (HIGH-AUDIT-01).
    pub secure_db_path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AdminUiCfg {
    pub enabled: bool,
    pub listen: String,
    #[serde(default)]
    pub keys_dir: Option<PathBuf>,
}

/// M3b W8 — offline-sync configuration.  Currently carries the
/// return-online detection probe tick interval; future offline-sync
/// settings (backlog drain cadence, STOP_MODE thresholds, etc) live
/// here too.
#[derive(Debug, Clone, Deserialize)]
pub struct OfflineCfg {
    /// Tick interval for the return-online probe (seconds).  Default
    /// 60s per M3b plan §Task 8 line 576.
    ///
    /// **Raw value.**  This field stores the operator-supplied value
    /// verbatim; it is NOT clamped at parse time.  Boot callers MUST
    /// route through [`OfflineCfg::clamped_probe_interval_seconds`]
    /// to obtain the safe `[PROBE_INTERVAL_MIN_SECONDS,
    /// PROBE_INTERVAL_MAX_SECONDS]` value and emit a WARN audit if
    /// the supplied value was outside bounds.  Reading this field
    /// directly is an API contract violation for runtime hot paths.
    /// Lower bound guards against accidental DPS overload; upper
    /// bound is one hour (operator pin).
    #[serde(default = "default_return_online_probe_interval_seconds")]
    pub return_online_probe_interval_seconds: u64,

    // ── T3 (RULING 3.3) — per-budget ENFORCEMENT toggles (refuse NEW ordinary
    //    ops over-budget). Tracking is ALWAYS on (RULING 3.2) regardless; only
    //    refusal is toggled. Defaults ON (RULING 3.3). Turning a budget off is
    //    an operator decision that never disables tracking OR the auto-Z below.
    /// Enforce the 24h shift-duration limit (refuse NEW SELL/RETURN once the
    /// open shift has run ≥ 24h). The UNCONDITIONAL auto-Z ticker acts at this
    /// boundary regardless of this toggle (RULING 3.4).
    #[serde(default = "default_true")]
    pub enforce_shift_24h: bool,
    /// Enforce the 36h continuous-offline-session limit (INV-09). Absent: enforced, unless
    /// [`emergency_regime`](Self::emergency_regime) lifts it. Read through
    /// [`OfflineCfg::session_36h_enforced`].
    #[serde(default)]
    pub enforce_offline_session_36h: Option<bool>,
    /// Enforce the 168h cumulative-offline-per-calendar-month limit (INV-10). Absent:
    /// enforced, unless [`emergency_regime`](Self::emergency_regime) lifts it. Read through
    /// [`OfflineCfg::month_168h_enforced`].
    #[serde(default)]
    pub enforce_offline_month_168h: Option<bool>,
    /// The emergency regime (owner's ruling 2026-12-16): for the period of martial law, a
    /// state of emergency or force majeure the law allows offline work and the use of the
    /// tax service's reserved numbers past 36 h in a row and 168 h a month (Law 265/95-ВР,
    /// section II, transitional point 13). `true` lifts BOTH limits — the refusal only:
    /// the time is still counted and shown, and every offline document still needs an
    /// unused offline code (art. 5; the code checks do not read this). Default `false`.
    /// With it, an explicit `enforce_offline_session_36h = true` or
    /// `enforce_offline_month_168h = true` is a contradiction refused at load
    /// ([`OfflineCfg::refuse_contradictory_limits`]); an explicit `false` beside it only
    /// repeats it. Without it, a per-limit `false` lifts that limit alone, as before.
    #[serde(default)]
    pub emergency_regime: bool,

    /// May the developer's collector send a register of this gateway offline for a term, and end
    /// that term early (`services::offline_sync::collector_wish`)? It binds the collector only,
    /// not a person at this PC.
    ///
    /// Default `true` — until the mass pilots are finished, then reviewed (the operator,
    /// 2026-12-22).
    #[serde(default = "default_true")]
    pub collector_may_force: bool,

    /// Move a register to OFFLINE by itself when the tax service cannot be reached
    /// (`services::offline_sync::auto_entry`): before a request is served, a connection
    /// to `[supervisor.dps].endpoint` is tried; if it cannot be opened
    /// `auto_enter_probe_attempts` times in a row and the register may work offline, it
    /// goes offline and the request is served offline. Default ON (the operator, 2026-12-27);
    /// `false`: an outage holds the document that met it.
    #[serde(default = "default_true")]
    pub auto_enter_on_unreachable: bool,
    /// How many failed connection attempts in a row make an outage (1..=10).
    #[serde(default = "default_auto_enter_probe_attempts")]
    pub auto_enter_probe_attempts: u32,
    /// How long one connection attempt may take, milliseconds (100..=10000).
    #[serde(default = "default_auto_enter_probe_timeout_ms")]
    pub auto_enter_probe_timeout_ms: u64,
    /// Move an `ONLINE` register to OFFLINE by itself, when a request arrives, while the tax
    /// service says it is not registered (`services::registration_check`) — by the same rules as an
    /// outage (`auto_entry::enter`), but its own switch: `auto_enter_on_unreachable` does not
    /// matter. Default `false` (the operator, 2026-12-31): the register goes offline by a person's
    /// order (`go-offline`) and refuses online documents until then.
    #[serde(default)]
    pub auto_enter_on_not_registered: bool,

    /// Ask the tax service for offline codes by itself when a register is running low
    /// (`services::offline_sync::auto_replenish`): ONLINE, shift OPENED, nothing of an
    /// offline session still to send, free codes at or below the minimum; and once right after a
    /// register was added or adopted. Default ON (the operator, 2026-12-27); `false`: codes come
    /// only from `prro admin request-offline-codes` and the maintenance page.
    #[serde(default = "default_true")]
    pub auto_replenish_codes: bool,
    /// Ask when a register's free codes are at or below this (1..=2000) — unless the
    /// register has its own `min_offline_codes`.
    #[serde(default = "default_auto_replenish_min_free")]
    pub auto_replenish_min_free: u32,
    /// How many codes to ask for (1..=2000) — unless the register has its own
    /// `max_offline_codes`.
    #[serde(default = "default_auto_replenish_batch")]
    pub auto_replenish_batch: u32,
    /// How often the registers are looked at, seconds (60..=3600).
    #[serde(default = "default_auto_replenish_check_interval_seconds")]
    pub auto_replenish_check_interval_seconds: u64,
    /// How long a register is left alone after the tax service said no, seconds
    /// (300..=86400).
    #[serde(default = "default_auto_replenish_backoff_seconds")]
    pub auto_replenish_backoff_seconds: u64,

    /// **DEPRECATED (RULING 3.4).** The May spec's per-FN auto-close toggle is
    /// superseded: the shift-limit auto-Z is now UNCONDITIONAL. This key is
    /// PARSED-BUT-IGNORED for config back-compat; on boot a one-time deprecation
    /// audit is emitted if it is present. Reading it changes NO behaviour.
    #[serde(default)]
    pub shift_autoclose_enabled: Option<bool>,
}

impl Default for OfflineCfg {
    fn default() -> Self {
        Self {
            return_online_probe_interval_seconds: default_return_online_probe_interval_seconds(),
            enforce_shift_24h: true,
            enforce_offline_session_36h: None,
            enforce_offline_month_168h: None,
            emergency_regime: false,
            collector_may_force: true,
            auto_enter_on_unreachable: true,
            auto_enter_probe_attempts: default_auto_enter_probe_attempts(),
            auto_enter_probe_timeout_ms: default_auto_enter_probe_timeout_ms(),
            auto_enter_on_not_registered: false,
            auto_replenish_codes: true,
            auto_replenish_min_free: default_auto_replenish_min_free(),
            auto_replenish_batch: default_auto_replenish_batch(),
            auto_replenish_check_interval_seconds: default_auto_replenish_check_interval_seconds(),
            auto_replenish_backoff_seconds: default_auto_replenish_backoff_seconds(),
            shift_autoclose_enabled: None,
        }
    }
}

fn default_auto_enter_probe_attempts() -> u32 {
    3
}

fn default_auto_enter_probe_timeout_ms() -> u64 {
    1500
}

fn default_auto_replenish_min_free() -> u32 {
    50
}

fn default_auto_replenish_batch() -> u32 {
    500
}

fn default_auto_replenish_check_interval_seconds() -> u64 {
    300
}

fn default_auto_replenish_backoff_seconds() -> u64 {
    3600
}

/// Shared serde default of every `[offline]` bool that is ON when the file does not name it.
fn default_true() -> bool {
    true
}

impl OfflineCfg {
    /// The automatic-entry probe settings, kept within sane bounds whatever the file
    /// says: `(attempts, timeout of one attempt, pause between attempts)`.
    pub fn auto_enter_probe(&self) -> (u32, std::time::Duration, std::time::Duration) {
        (
            self.auto_enter_probe_attempts.clamp(1, 10),
            std::time::Duration::from_millis(self.auto_enter_probe_timeout_ms.clamp(100, 10_000)),
            std::time::Duration::from_millis(300),
        )
    }

    /// The automatic-replenish settings, kept within sane bounds whatever the file says.
    pub fn auto_replenish(&self) -> crate::services::offline_sync::auto_replenish::Settings {
        use std::time::Duration;
        crate::services::offline_sync::auto_replenish::Settings {
            enabled: self.auto_replenish_codes,
            min_free: i64::from(self.auto_replenish_min_free.clamp(1, 2000)),
            batch: i64::from(self.auto_replenish_batch.clamp(1, 2000)),
            check_every: Duration::from_secs(
                self.auto_replenish_check_interval_seconds.clamp(60, 3600),
            ),
            backoff: Duration::from_secs(self.auto_replenish_backoff_seconds.clamp(300, 86_400)),
            reach_timeout: self.auto_enter_probe().1,
        }
    }

    /// The per-budget enforcement toggle set consumed by the write-path
    /// admission gate (`services::time_budget::EnforcementToggles`).
    pub fn enforcement_toggles(&self) -> crate::services::time_budget::EnforcementToggles {
        crate::services::time_budget::EnforcementToggles {
            shift_24h: self.enforce_shift_24h,
            session_36h: self.session_36h_enforced(),
            month_168h: self.month_168h_enforced(),
        }
    }

    /// Is the 36 h offline-session limit enforced? Not under the emergency regime, nor when
    /// `enforce_offline_session_36h = false`.
    pub fn session_36h_enforced(&self) -> bool {
        self.session_36h_lifted_by().is_none()
    }

    /// Is the 168 h monthly offline limit enforced? Not under the emergency regime, nor when
    /// `enforce_offline_month_168h = false`.
    pub fn month_168h_enforced(&self) -> bool {
        self.month_168h_lifted_by().is_none()
    }

    /// The config key that lifts the 36 h limit, if one does — the regime first.
    pub fn session_36h_lifted_by(&self) -> Option<&'static str> {
        lifted_by(
            self.emergency_regime,
            self.enforce_offline_session_36h,
            "offline.enforce_offline_session_36h",
        )
    }

    /// The config key that lifts the 168 h limit, if one does — the regime first.
    pub fn month_168h_lifted_by(&self) -> Option<&'static str> {
        lifted_by(
            self.emergency_regime,
            self.enforce_offline_month_168h,
            "offline.enforce_offline_month_168h",
        )
    }

    /// Which offline time limits config lifts, and by which key (the write path's
    /// once-per-crossing audit row, `services::offline_regime`).
    pub fn lifted_limits(&self) -> crate::services::offline_regime::LiftedLimits {
        crate::services::offline_regime::LiftedLimits {
            session_36h: self.session_36h_lifted_by(),
            month_168h: self.month_168h_lifted_by(),
        }
    }

    /// Refuse a config that both declares the emergency regime and asks to enforce a limit
    /// the regime lifts: which one was meant cannot be told, so nothing is guessed.
    pub fn refuse_contradictory_limits(&self) -> anyhow::Result<()> {
        if !self.emergency_regime {
            return Ok(());
        }
        for (key, value) in [
            (
                "enforce_offline_session_36h",
                self.enforce_offline_session_36h,
            ),
            (
                "enforce_offline_month_168h",
                self.enforce_offline_month_168h,
            ),
        ] {
            if value == Some(true) {
                anyhow::bail!(
                    "[offline] emergency_regime = true lifts the 36 h and 168 h offline limits, \
                     but {key} = true asks to enforce one of them — the two contradict each \
                     other; remove one of the two lines"
                );
            }
        }
        Ok(())
    }
}

/// The key that lifts a limit: the regime, else an explicit per-limit `false`.
fn lifted_by(
    regime: bool,
    per_limit: Option<bool>,
    per_limit_key: &'static str,
) -> Option<&'static str> {
    if regime {
        Some("offline.emergency_regime")
    } else if per_limit == Some(false) {
        Some(per_limit_key)
    } else {
        None
    }
}

fn default_return_online_probe_interval_seconds() -> u64 {
    60
}

/// Inclusive clamp bounds for `return_online_probe_interval_seconds`.
/// Public so callers (App::boot, doctor, tests) read the same source
/// of truth.
pub const PROBE_INTERVAL_MIN_SECONDS: u64 = 5;
pub const PROBE_INTERVAL_MAX_SECONDS: u64 = 3600;

impl OfflineCfg {
    /// Validate + clamp `return_online_probe_interval_seconds` to
    /// `[PROBE_INTERVAL_MIN_SECONDS, PROBE_INTERVAL_MAX_SECONDS]`.
    /// Returns `(clamped_value, was_clamped)` so callers can emit a
    /// WARN audit if the operator-supplied value was outside bounds.
    pub fn clamped_probe_interval_seconds(&self) -> (u64, bool) {
        let raw = self.return_online_probe_interval_seconds;
        let clamped = raw.clamp(PROBE_INTERVAL_MIN_SECONDS, PROBE_INTERVAL_MAX_SECONDS);
        (clamped, clamped != raw)
    }
}

/// RS-1 — runtime supervisor configuration.  The supervisor (Serve path)
/// builds the composition root (per-FN `DpsChannel` + `SigningContext` via
/// the operator key loader), runs boot reconciliation under the global
/// reconcile mutex, then spawns the drain + return-online loops.
///
/// Gated by `enabled` (default **false**) so the binary ships M1-idle
/// until the pilot DB + live DPS channel are validated.  This is the
/// rollback seam: turning the supervisor on/off is a config flip, never a
/// code revert.
#[derive(Debug, Clone, Deserialize)]
pub struct SupervisorCfg {
    /// Master on/off for the runtime spine.  Default **false** = the
    /// binary boots and idles (M1 behaviour) regardless of the other
    /// fields.  Only when `true` does Serve construct the channel +
    /// bindings + supervisor and spawn the loops.
    #[serde(default)]
    pub enabled: bool,

    /// DPS fiscal-service wire config.  Validated at supervisor startup
    /// (NOT at parse time) so a default-off binary with no `endpoint`
    /// still boots unchanged.
    #[serde(default)]
    pub dps: DpsCfg,

    /// Offline-backlog drain-ticker cadence (seconds).  **Raw value** —
    /// route boot callers through
    /// [`SupervisorCfg::clamped_drain_interval_seconds`].  The per-FN
    /// exponential-backoff gating lives inside
    /// `drain_offline_backlog_scheduled`, so this is just the wake cadence.
    #[serde(default = "default_drain_interval_seconds")]
    pub drain_interval_seconds: u64,

    /// Graceful-shutdown grace window (seconds) — the max time the
    /// supervisor waits for a tick loop to finish its in-flight pass after
    /// the shutdown signal before proceeding to `drop(App)` (F2).  **Raw
    /// value** — route boot callers through
    /// [`SupervisorCfg::clamped_shutdown_grace_seconds`].  On elapse the
    /// supervisor proceeds anyway: the per-doc W9b drain is crash-safe, so a
    /// cut between docs (or mid-DPS-call via idempotency) is crash-equivalent
    /// and re-drained on next boot.  **Deployment:** set the orchestrator
    /// stop timeout (systemd `TimeoutStopSec`, docker `stop_grace_period`)
    /// GREATER than this value so the grace path runs before SIGKILL.
    #[serde(default = "default_shutdown_grace_seconds")]
    pub shutdown_grace_seconds: u64,

    /// B1 online-convergence tick cadence (seconds).  **Raw value** — route
    /// boot callers through
    /// [`SupervisorCfg::clamped_online_convergence_interval_seconds`].  Like
    /// the drain ticker this is just the wake cadence; the convergence tick is
    /// SELECT-first (an empty tick issues zero wire calls), so it carries no
    /// per-FN backoff gating.
    #[serde(default = "default_online_convergence_interval_seconds")]
    pub online_convergence_interval_seconds: u64,

    /// T3 (RULING 3.4) — the UNCONDITIONAL auto-Z ticker cadence (seconds). Each
    /// tick recomputes the 24h shift budget for every FN and makes a durable Z
    /// attempt at any shift that has crossed the boundary — regardless of any
    /// enforcement toggle. **Raw value** — route boot callers through
    /// [`SupervisorCfg::clamped_auto_z_interval_seconds`]. Like the drain/
    /// convergence tickers this is just the wake cadence.
    #[serde(default = "default_auto_z_interval_seconds")]
    pub auto_z_interval_seconds: u64,
}

impl Default for SupervisorCfg {
    /// Hand-written (NOT derived) so a missing `[supervisor]` table yields
    /// the same field values as a present table with the fields omitted (a
    /// derived `Default` would give `0` → clamped to the floor).
    fn default() -> Self {
        Self {
            enabled: false,
            dps: DpsCfg::default(),
            drain_interval_seconds: default_drain_interval_seconds(),
            shutdown_grace_seconds: default_shutdown_grace_seconds(),
            online_convergence_interval_seconds: default_online_convergence_interval_seconds(),
            auto_z_interval_seconds: default_auto_z_interval_seconds(),
        }
    }
}

fn default_drain_interval_seconds() -> u64 {
    60
}

fn default_shutdown_grace_seconds() -> u64 {
    // Aligned with the default DPS request timeout (30s) so the out-of-box
    // config does NOT trip the startup "grace < dps timeout" WARN — an
    // in-flight drain DPS call can finish within grace on the default config.
    30
}

/// Inclusive clamp bounds for the drain-ticker cadence.
pub const DRAIN_INTERVAL_MIN_SECONDS: u64 = 5;
pub const DRAIN_INTERVAL_MAX_SECONDS: u64 = 3600;

/// Inclusive clamp bounds for the shutdown grace window.  Upper bound is
/// kept at the systemd default `TimeoutStopSec` (90s) minus headroom so a
/// default unit file still SIGTERMs cleanly; operators who raise
/// `TimeoutStopSec` can raise the grace to match.
pub const SHUTDOWN_GRACE_MIN_SECONDS: u64 = 1;
pub const SHUTDOWN_GRACE_MAX_SECONDS: u64 = 80;

fn default_online_convergence_interval_seconds() -> u64 {
    60
}

/// Inclusive clamp bounds for the online-convergence tick cadence.  Floor is
/// higher than the drain floor (5s) — convergence is a slow OCF-5 backstop for
/// resting `SENT`/`KVT1`, not a latency-sensitive path, so 15s avoids needless
/// wire chatter while still bounding the worst-case KVT1-hang dwell.
pub const ONLINE_CONVERGENCE_INTERVAL_MIN_SECONDS: u64 = 15;
pub const ONLINE_CONVERGENCE_INTERVAL_MAX_SECONDS: u64 = 3600;

/// T3 (RULING 3.4) — default auto-Z tick cadence (seconds). 5min: the 24h
/// boundary is coarse, so a tight cadence buys nothing; a tick after the wall is
/// still well inside the operator's tolerance, and the tracking gate blocks new
/// sales in the interim regardless.
fn default_auto_z_interval_seconds() -> u64 {
    300
}
/// Inclusive clamp bounds for the auto-Z tick cadence. Floor 15s (a shift-limit
/// close is not latency-sensitive); ceiling 1h.
pub const AUTO_Z_INTERVAL_MIN_SECONDS: u64 = 15;
pub const AUTO_Z_INTERVAL_MAX_SECONDS: u64 = 3600;

impl SupervisorCfg {
    /// Validate + clamp `drain_interval_seconds` to
    /// `[DRAIN_INTERVAL_MIN_SECONDS, DRAIN_INTERVAL_MAX_SECONDS]`.  Returns
    /// `(clamped_value, was_clamped)` for the WARN-audit pattern.
    pub fn clamped_drain_interval_seconds(&self) -> (u64, bool) {
        let raw = self.drain_interval_seconds;
        let clamped = raw.clamp(DRAIN_INTERVAL_MIN_SECONDS, DRAIN_INTERVAL_MAX_SECONDS);
        (clamped, clamped != raw)
    }

    /// Validate + clamp `shutdown_grace_seconds` to
    /// `[SHUTDOWN_GRACE_MIN_SECONDS, SHUTDOWN_GRACE_MAX_SECONDS]`.  Returns
    /// `(clamped_value, was_clamped)` for the WARN-audit pattern.
    pub fn clamped_shutdown_grace_seconds(&self) -> (u64, bool) {
        let raw = self.shutdown_grace_seconds;
        let clamped = raw.clamp(SHUTDOWN_GRACE_MIN_SECONDS, SHUTDOWN_GRACE_MAX_SECONDS);
        (clamped, clamped != raw)
    }

    /// Validate + clamp `online_convergence_interval_seconds` to
    /// `[ONLINE_CONVERGENCE_INTERVAL_MIN_SECONDS,
    /// ONLINE_CONVERGENCE_INTERVAL_MAX_SECONDS]`.  Returns
    /// `(clamped_value, was_clamped)` for the WARN-audit pattern — mirror of
    /// [`SupervisorCfg::clamped_drain_interval_seconds`].
    pub fn clamped_online_convergence_interval_seconds(&self) -> (u64, bool) {
        let raw = self.online_convergence_interval_seconds;
        let clamped = raw.clamp(
            ONLINE_CONVERGENCE_INTERVAL_MIN_SECONDS,
            ONLINE_CONVERGENCE_INTERVAL_MAX_SECONDS,
        );
        (clamped, clamped != raw)
    }

    /// T3 (RULING 3.4) — validate + clamp `auto_z_interval_seconds` to
    /// `[AUTO_Z_INTERVAL_MIN_SECONDS, AUTO_Z_INTERVAL_MAX_SECONDS]`. Mirror of
    /// [`SupervisorCfg::clamped_online_convergence_interval_seconds`].
    pub fn clamped_auto_z_interval_seconds(&self) -> (u64, bool) {
        let raw = self.auto_z_interval_seconds;
        let clamped = raw.clamp(AUTO_Z_INTERVAL_MIN_SECONDS, AUTO_Z_INTERVAL_MAX_SECONDS);
        (clamped, clamped != raw)
    }
}

/// RS-4 (audit pass-2, item 4) — production backup / retention config.  Mirror
/// of the `[supervisor]` clamp/default pattern.  The `[backup]` section is
/// optional and default-ENABLED (a config with no section still gets hourly
/// snapshots of both DB files with sane retention).
#[derive(Debug, Clone, Deserialize)]
pub struct BackupCfg {
    /// Master switch.  `false` → the supervisor never spawns the backup loop.
    #[serde(default = "default_backup_enabled")]
    pub enabled: bool,
    /// Directory snapshots are written to (created if missing).  A path on a
    /// SECOND physical device is strongly recommended — see
    /// `docs/operations/RETENTION_POLICY.md`.
    #[serde(default = "default_backup_dir")]
    pub dir: PathBuf,
    /// Snapshot cadence (seconds).  **Raw value** — route callers through
    /// [`BackupCfg::clamped_interval_seconds`].
    #[serde(default = "default_backup_interval_seconds")]
    pub interval_seconds: u64,
    /// Retain at least this many most-recent snapshots per label, regardless of
    /// age.
    #[serde(default = "default_backup_keep_last")]
    pub keep_last: usize,
    /// Prune snapshots older than this many days — but only those ALSO beyond
    /// `keep_last` (the two conditions are ANDed: a snapshot survives if it is
    /// within the keep_last window OR younger than `max_age_days`).
    #[serde(default = "default_backup_max_age_days")]
    pub max_age_days: u64,
    /// PR-B (RS-4) — boot stale-tip guard master switch.  `true` (default):
    /// on each boot, per FN with runtime deps and a non-empty ACK tail, the
    /// node verifies its last ACK doc's `server_fiscal_no` against DPS
    /// (`lastChk`) and BLOCKS itself on divergence (stale restore / foreign
    /// fiscalisation).  `false`: kill-switch for false positives in the
    /// field — guard short-circuits with an INFO log, zero wire, zero audit.
    #[serde(default = "default_backup_tip_guard_enabled")]
    pub tip_guard_enabled: bool,
}

impl Default for BackupCfg {
    /// Hand-written (NOT derived) so a missing `[backup]` table yields the same
    /// field values as a present table with the fields omitted.
    fn default() -> Self {
        Self {
            enabled: default_backup_enabled(),
            dir: default_backup_dir(),
            interval_seconds: default_backup_interval_seconds(),
            keep_last: default_backup_keep_last(),
            max_age_days: default_backup_max_age_days(),
            tip_guard_enabled: default_backup_tip_guard_enabled(),
        }
    }
}

fn default_backup_enabled() -> bool {
    true
}
fn default_backup_dir() -> PathBuf {
    PathBuf::from("var/backups")
}
fn default_backup_interval_seconds() -> u64 {
    3600
}
fn default_backup_keep_last() -> usize {
    30
}
fn default_backup_max_age_days() -> u64 {
    14
}
fn default_backup_tip_guard_enabled() -> bool {
    true
}

/// Inclusive clamp bounds for the backup snapshot cadence (5 min … 1 day).
pub const BACKUP_INTERVAL_MIN_SECONDS: u64 = 300;
pub const BACKUP_INTERVAL_MAX_SECONDS: u64 = 86_400;

impl BackupCfg {
    /// Validate + clamp `interval_seconds` to
    /// `[BACKUP_INTERVAL_MIN_SECONDS, BACKUP_INTERVAL_MAX_SECONDS]`.  Returns
    /// `(clamped_value, was_clamped)` for the WARN pattern — mirror of
    /// [`SupervisorCfg::clamped_drain_interval_seconds`].
    pub fn clamped_interval_seconds(&self) -> (u64, bool) {
        let raw = self.interval_seconds;
        let clamped = raw.clamp(BACKUP_INTERVAL_MIN_SECONDS, BACKUP_INTERVAL_MAX_SECONDS);
        (clamped, clamped != raw)
    }
}

/// DPS fiscal-service connection config.  RS-1 is **wire-only**:
/// server-trust TLS (no client certificate) because DPS authentication is
/// application-layer CMS, not mTLS.
#[derive(Debug, Clone, Deserialize)]
pub struct DpsCfg {
    /// Endpoint URL, e.g. `https://cabinet.tax.gov.ua:9443`.
    ///
    /// **`Option`, not a required field.**  Absence is a parse-time
    /// no-op so an `enabled = false` binary boots without it (operator
    /// refinement 2026-05-30).  It is **fail-closed at supervisor
    /// startup** via [`SupervisorCfg::require_dps_endpoint`], which errors
    /// when `enabled = true` and the endpoint is missing/blank — unlike
    /// `secure_db_path`, which fails at parse time for ALL configs.
    #[serde(default)]
    pub endpoint: Option<String>,

    /// The address for TEST registers (`fiscal_mode = test`), when the gateway also has
    /// production ones: a test register then talks to THIS address and a production one
    /// to `endpoint` (`runtime::environment_guard::route`). It must be a test address —
    /// the demo server or a local one. Absent: test registers use `endpoint` when that is
    /// itself a test address, otherwise the tax service's demo server.
    #[serde(default)]
    pub test_endpoint: Option<String>,

    /// The tax service's PRODUCTION command API (`/fs/cmd`, `transports::dps_cmd`) — the
    /// read-only questions: the tax service's clock (the PC-clock check,
    /// `runtime::clock_check`) and the registers a key may work with ("Заповнити з ДПС" on
    /// the admin page). The tax service's own address is
    /// `http://fs.tax.gov.ua:8609/fs/cmd` (`dps_cmd::DEFAULT_COMMAND_URL`).
    ///
    /// **No default, deliberately** (like `endpoint`): an absent address means nothing asks
    /// the command API — the clock check does not run and the admin page says the address is
    /// not set. So no configuration (a test's included) reaches the tax service unless it
    /// names the address itself. The demo server has no command API: a test register is never
    /// asked about here.
    #[serde(default)]
    pub command_url: Option<String>,

    /// Per-request gRPC deadline (seconds).  **Raw value** — route boot
    /// callers through [`DpsCfg::clamped_request_timeout_seconds`].
    #[serde(default = "default_dps_request_timeout_seconds")]
    pub request_timeout_seconds: u64,
}

fn default_dps_request_timeout_seconds() -> u64 {
    30
}

impl Default for DpsCfg {
    /// Hand-written (NOT derived) so that a missing `[supervisor.dps]`
    /// table yields the SAME `request_timeout_seconds` as a present table
    /// with the field omitted.  A derived `Default` would give `0`
    /// (→ clamped to the 1s floor), making the effective timeout depend
    /// on whether the operator wrote the `[supervisor.dps]` header — a
    /// silent inconsistency.  Keep this in sync with the
    /// `#[serde(default = ...)]` on `request_timeout_seconds`.
    fn default() -> Self {
        Self {
            endpoint: None,
            test_endpoint: None,
            command_url: None,
            request_timeout_seconds: default_dps_request_timeout_seconds(),
        }
    }
}

/// Inclusive clamp bounds for the DPS per-request timeout.  Public so
/// boot callers read the same source of truth.
pub const DPS_REQUEST_TIMEOUT_MIN_SECONDS: u64 = 1;
pub const DPS_REQUEST_TIMEOUT_MAX_SECONDS: u64 = 120;

impl DpsCfg {
    /// Validate + clamp `request_timeout_seconds` to
    /// `[DPS_REQUEST_TIMEOUT_MIN_SECONDS, DPS_REQUEST_TIMEOUT_MAX_SECONDS]`.
    /// Returns `(clamped_value, was_clamped)` so callers can emit a WARN
    /// audit if the operator-supplied value was outside bounds.
    pub fn clamped_request_timeout_seconds(&self) -> (u64, bool) {
        let raw = self.request_timeout_seconds;
        let clamped = raw.clamp(
            DPS_REQUEST_TIMEOUT_MIN_SECONDS,
            DPS_REQUEST_TIMEOUT_MAX_SECONDS,
        );
        (clamped, clamped != raw)
    }
}

impl SupervisorCfg {
    /// Fail-closed DPS endpoint resolution — invoked **at supervisor
    /// startup**, not at config parse time.  Returns:
    /// - `Ok(None)` when the supervisor is disabled (binary stays M1-idle);
    /// - `Ok(Some(endpoint))` when enabled with a non-blank endpoint;
    /// - `Err` when `enabled = true` but the endpoint is missing/blank.
    ///
    /// The parse-vs-startup split is deliberate (operator refinement
    /// 2026-05-30): a default-off binary must boot without a
    /// `[supervisor.dps] endpoint`, while an *enabled* supervisor must
    /// fail-closed rather than silently dial nothing.
    pub fn require_dps_endpoint(&self) -> anyhow::Result<Option<String>> {
        if !self.enabled {
            return Ok(None);
        }
        match self.dps.endpoint.as_deref().map(str::trim) {
            Some(ep) if !ep.is_empty() => Ok(Some(ep.to_string())),
            _ => anyhow::bail!(
                "supervisor.enabled = true but supervisor.dps.endpoint is missing or blank \
                 (fail-closed: an enabled supervisor must have an explicit DPS endpoint)"
            ),
        }
    }

    /// The address for TEST registers, when one is configured (trimmed, non-blank).
    pub fn dps_test_endpoint(&self) -> Option<String> {
        self.dps
            .test_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    }

    /// The production command API's address, when one is configured (trimmed, non-blank).
    pub fn dps_command_url(&self) -> Option<String> {
        self.dps
            .command_url
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    }
}

/// `[clock_check]` — this PC's clock against the tax service's (`runtime::clock_check`).
///
/// A receipt carries this PC's time, and the offline limits are counted on it: a wrong clock
/// means wrong fiscal times. The service asks the tax service's clock (`ServerState`, at the
/// command API `[supervisor.dps] command_url`) at start and every `interval_seconds`, and
/// warns — the log, one audit row per change, a banner on the admin page — when the two
/// differ by more than `max_skew_seconds`. It never sets the clock and never stops a sale.
/// It asks only while the gateway has a production register (the demo server has no command
/// API) and only when `command_url` is set.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ClockCheckCfg {
    pub enabled: bool,
    /// How often (seconds). **Raw value** — read it through
    /// [`ClockCheckCfg::clamped_interval_seconds`].
    pub interval_seconds: u64,
    /// The largest difference that is still "on time" (seconds). **Raw value** — read it
    /// through [`ClockCheckCfg::clamped_max_skew_seconds`].
    pub max_skew_seconds: u64,
}

/// Hourly: a PC clock drifts by seconds a day, so an hour finds a broken time sync long
/// before it matters, at one small unsigned request an hour.
pub const DEFAULT_CLOCK_CHECK_INTERVAL_SECONDS: u64 = 3600;
pub const CLOCK_CHECK_INTERVAL_MIN_SECONDS: u64 = 300;
pub const CLOCK_CHECK_INTERVAL_MAX_SECONDS: u64 = 86_400;

/// One minute. A PC whose time is synchronised (Windows does it by itself) is within a
/// second or two of the tax service; the measurement itself is good to half a round trip,
/// and the check trusts no round trip over 10 s (`clock_check::MAX_ROUND_TRIP`) — so to 5 s.
/// A difference of a minute is
/// therefore no jitter but a clock that is not being synchronised — and it is the smallest
/// one a printed receipt (hours:minutes) shows. A wrong time zone or a missed daylight-saving
/// change (an hour) and a flat CMOS battery (days) are far above it.
pub const DEFAULT_CLOCK_MAX_SKEW_SECONDS: u64 = 60;
pub const CLOCK_MAX_SKEW_MIN_SECONDS: u64 = 10;
pub const CLOCK_MAX_SKEW_MAX_SECONDS: u64 = 3600;

impl Default for ClockCheckCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: DEFAULT_CLOCK_CHECK_INTERVAL_SECONDS,
            max_skew_seconds: DEFAULT_CLOCK_MAX_SKEW_SECONDS,
        }
    }
}

impl ClockCheckCfg {
    /// `interval_seconds` within `[CLOCK_CHECK_INTERVAL_MIN_SECONDS,
    /// CLOCK_CHECK_INTERVAL_MAX_SECONDS]`; `(value, was_clamped)`.
    pub fn clamped_interval_seconds(&self) -> (u64, bool) {
        let raw = self.interval_seconds;
        let clamped = raw.clamp(
            CLOCK_CHECK_INTERVAL_MIN_SECONDS,
            CLOCK_CHECK_INTERVAL_MAX_SECONDS,
        );
        (clamped, clamped != raw)
    }

    /// `max_skew_seconds` within `[CLOCK_MAX_SKEW_MIN_SECONDS, CLOCK_MAX_SKEW_MAX_SECONDS]`;
    /// `(value, was_clamped)`.
    pub fn clamped_max_skew_seconds(&self) -> (u64, bool) {
        let raw = self.max_skew_seconds;
        let clamped = raw.clamp(CLOCK_MAX_SKEW_MIN_SECONDS, CLOCK_MAX_SKEW_MAX_SECONDS);
        (clamped, clamped != raw)
    }
}

/// `[registration]` — how often the tax service is asked whether it still holds each register
/// (`services::registration_check`). One signed question per register: at the start, then every
/// `check_every_secs`; more often by itself while an answer "not registered" is being confirmed.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RegistrationCfg {
    /// **Raw value** — read it through [`RegistrationCfg::clamped_check_every_secs`].
    pub check_every_secs: u64,
}

/// Six hours: a register taken off the books is found on the same working day even if it issues
/// nothing; one that issues is found at its first refused document.
pub const DEFAULT_REGISTRATION_CHECK_EVERY_SECS: u64 = 21_600;
pub const REGISTRATION_CHECK_EVERY_MIN_SECS: u64 = 600;
pub const REGISTRATION_CHECK_EVERY_MAX_SECS: u64 = 86_400;

impl Default for RegistrationCfg {
    fn default() -> Self {
        Self {
            check_every_secs: DEFAULT_REGISTRATION_CHECK_EVERY_SECS,
        }
    }
}

impl RegistrationCfg {
    /// `check_every_secs` within `[REGISTRATION_CHECK_EVERY_MIN_SECS,
    /// REGISTRATION_CHECK_EVERY_MAX_SECS]`; `(value, was_clamped)`.
    pub fn clamped_check_every_secs(&self) -> (u64, bool) {
        let raw = self.check_every_secs;
        let clamped = raw.clamp(
            REGISTRATION_CHECK_EVERY_MIN_SECS,
            REGISTRATION_CHECK_EVERY_MAX_SECS,
        );
        (clamped, clamped != raw)
    }
}

impl AppConfig {
    pub fn from_toml(s: &str) -> anyhow::Result<Self> {
        let cfg: Self = toml::from_str(s)?;
        cfg.updates.refuse_credentials()?;
        cfg.telemetry.refuse_plain_http()?;
        cfg.offline.refuse_contradictory_limits()?;
        cfg.ingress.refuse_bad_sources()?;
        Ok(cfg)
    }
}

// An address as it is shown, logged or recorded (no user name or password), and whether one
// carries any: in the shared release-trust crate (slice K1, the download names its source by
// them), re-exported here at their old paths.
pub use prro_release_trust::{carries_credentials, shown_address, without_credentials};

#[cfg(test)]
mod tests {
    use super::*;

    // ─── RS-2 D2 — loopback-only bind guard (piece-1) ─────────────

    fn rest_listener(fn_id: &str, addr: &str) -> ListenerCfg {
        ListenerCfg {
            kind: ListenerKind::RestHttp,
            port: 8080,
            driver_id: "drv".to_string(),
            fiscal_number: fn_id.to_string(),
            listen_addr: addr.to_string(),
        }
    }

    /// An update source's address is logged and shown: one that carries a user name or a
    /// password is refused when the config is read, with an error that names the setting and
    /// does not repeat the address. An `@` after the host is not a credential.
    #[test]
    fn an_update_source_with_credentials_is_refused_at_load() {
        const SECRET: &str = "CFGPROBE5150";
        let with = |url: &str| {
            format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
                 secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\n\
                 listen = \"127.0.0.1:0\"\n\n[updates]\nmanifest_url = \"{url}\"\n"
            )
        };
        for url in [
            format!("https://upd:{SECRET}@u.example/rel/manifest.json"),
            format!("https://{SECRET}@u.example/rel/manifest.json"),
            format!("https://upd:{SECRET}@u.example"),
        ] {
            let e = format!("{:#}", AppConfig::from_toml(&with(&url)).expect_err(&url));
            assert!(e.contains("[updates] manifest_url"), "{e}");
            assert!(!e.contains(SECRET), "{e}");
        }
        for url in [
            "https://u.example/rel/manifest.json",
            "https://u.example/rel/a@b/manifest.json",
            "https://u.example/manifest.json?from=a@b",
        ] {
            let cfg = AppConfig::from_toml(&with(url)).expect(url);
            assert_eq!(cfg.updates.manifest_url.as_deref(), Some(url));
        }
    }

    /// The collector's address is https, or this computer's own: anything else is refused when the
    /// config is read, with an error that names the setting, says what to write and does not
    /// repeat the address.
    #[test]
    fn a_collector_reached_in_the_open_is_refused_at_load() {
        let with = |url: &str| {
            format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
                 secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\n\
                 listen = \"127.0.0.1:0\"\n\n[telemetry]\nurl = \"{url}\"\n"
            )
        };
        for url in [
            "http://collector.example",
            "HTTP://collector.example/base",
            "http://127.0.0.1@collector.example",
            "http://localhost.collector.example",
            "http://127.0.0.1.collector.example",
            "http://192.0.2.7:8080",
            "http://[2001:db8::1]",
            "ftp://collector.example",
            "collector.example",
            "https://",
        ] {
            let e = format!("{:#}", AppConfig::from_toml(&with(url)).expect_err(url));
            assert!(e.contains("[telemetry] url"), "{url}: {e}");
            assert!(e.contains("write it as `https://"), "{url}: {e}");
            assert!(!e.contains("collector.example"), "{url}: {e}");
        }
        for url in [
            "https://collector.example",
            "HTTPS://collector.example/base",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            let cfg = AppConfig::from_toml(&with(url)).expect(url);
            assert_eq!(cfg.telemetry.url(), Some(url));
        }
        let none = AppConfig::from_toml(&with(" ")).expect("a blank address is none");
        assert_eq!(none.telemetry.url(), None);
    }

    /// The emergency regime (owner's ruling 2026-12-16): `[offline] emergency_regime = true`
    /// lifts both offline time limits and is named as what lifted them; an explicit `false`
    /// beside it only repeats it; an explicit `true` beside it is refused at load, naming the
    /// key. Without it the per-limit keys work alone, as before; nothing given = both enforced.
    #[test]
    fn the_emergency_regime_lifts_both_offline_limits_and_a_contradiction_is_refused() {
        let with = |offline: &str| {
            format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
                 secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\n\
                 listen = \"127.0.0.1:0\"\n\n[offline]\n{offline}\n"
            )
        };
        let load = |offline: &str| AppConfig::from_toml(&with(offline)).map(|c| c.offline);

        // Nothing given: both enforced, nothing lifted.
        let o = load("").unwrap();
        assert!(o.session_36h_enforced() && o.month_168h_enforced());
        assert_eq!(o.lifted_limits(), Default::default());
        let t = o.enforcement_toggles();
        assert!(t.shift_24h && t.session_36h && t.month_168h);

        // The regime: both lifted, by the regime's key; the 24 h shift limit untouched.
        for offline in [
            "emergency_regime = true",
            "emergency_regime = true\nenforce_offline_session_36h = false",
            "emergency_regime = true\nenforce_offline_month_168h = false",
        ] {
            let o = load(offline).expect(offline);
            assert!(
                !o.session_36h_enforced() && !o.month_168h_enforced(),
                "{offline}"
            );
            assert_eq!(o.session_36h_lifted_by(), Some("offline.emergency_regime"));
            assert_eq!(o.month_168h_lifted_by(), Some("offline.emergency_regime"));
            let t = o.enforcement_toggles();
            assert!(t.shift_24h && !t.session_36h && !t.month_168h, "{offline}");
        }

        // A contradiction: refused, naming the key that contradicts the regime.
        for (offline, key) in [
            (
                "emergency_regime = true\nenforce_offline_session_36h = true",
                "enforce_offline_session_36h = true",
            ),
            (
                "emergency_regime = true\nenforce_offline_month_168h = true",
                "enforce_offline_month_168h = true",
            ),
        ] {
            let e = format!("{:#}", load(offline).expect_err(offline));
            assert!(e.contains("emergency_regime = true"), "{e}");
            assert!(e.contains(key), "{e}");
        }

        // No regime: a per-limit `false` lifts that one alone; `emergency_regime = false`
        // changes nothing.
        let o = load("enforce_offline_session_36h = false").unwrap();
        assert!(!o.session_36h_enforced() && o.month_168h_enforced());
        assert_eq!(
            o.session_36h_lifted_by(),
            Some("offline.enforce_offline_session_36h")
        );
        assert_eq!(o.month_168h_lifted_by(), None);
        let o = load("emergency_regime = false\nenforce_offline_month_168h = false").unwrap();
        assert!(o.session_36h_enforced() && !o.month_168h_enforced());
        assert_eq!(
            o.month_168h_lifted_by(),
            Some("offline.enforce_offline_month_168h")
        );
        let o = load("emergency_regime = false\nenforce_offline_session_36h = true").unwrap();
        assert!(o.session_36h_enforced() && o.month_168h_enforced());
    }

    /// `[ingress] sources`: `webcheck` alone when nothing is said; a list replaces it; a name no
    /// path could carry as written, and an empty list, are refused when the config is read.
    #[test]
    fn source_names_are_a_list_and_a_bad_one_is_refused_at_load() {
        let load = |section: &str| {
            AppConfig::from_toml(&format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
                 secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\n\
                 listen = \"127.0.0.1:0\"\n\n{section}\n"
            ))
        };
        for section in ["", "[ingress]"] {
            assert_eq!(load(section).unwrap().ingress.sources, ["webcheck"]);
        }
        let longest = "a".repeat(32);
        let cfg = load(&format!(
            "[ingress]\nsources = [\"webcheck\", \"pos-2_a\", \"{longest}\"]"
        ))
        .unwrap();
        for name in ["webcheck", "pos-2_a", &longest] {
            assert!(cfg.ingress.accepts(name), "{name}");
        }
        assert!(!cfg.ingress.accepts("pos-2"));
        // A list replaces the default, it does not add to it.
        assert!(!load("[ingress]\nsources = [\"pos\"]")
            .unwrap()
            .ingress
            .accepts("webcheck"));
        for bad in ["", "WebCheck", "a b", "a/b", "каса", "a.b", &"a".repeat(33)] {
            let e = format!(
                "{:#}",
                load(&format!("[ingress]\nsources = [\"webcheck\", \"{bad}\"]")).expect_err(bad)
            );
            assert!(e.contains(&format!("{bad:?}")), "{e}");
        }
        let e = format!("{:#}", load("[ingress]\nsources = []").unwrap_err());
        assert!(e.contains("[ingress] sources is empty"), "{e}");
    }

    /// `listen_addr` is optional in TOML and defaults to loopback.
    #[test]
    fn listen_addr_defaults_to_loopback() {
        let toml = r#"
            app_name = "prro"
            version = "0.1.0"
            [database]
            db_path = "var/prro.db"
            secure_db_path = "var/secure.db"
            [admin_ui]
            enabled = false
            listen = "127.0.0.1:8081"
            [[listeners]]
            type = "rest_http"
            port = 8080
            driver_id = "drv"
            fn = "4000000001"
        "#;
        let cfg = AppConfig::from_toml(toml).expect("parse must succeed");
        assert_eq!(cfg.listeners[0].listen_addr, "127.0.0.1");
    }

    /// Loopback v4 (`127.0.0.0/8`) and v6 (`::1`) pass the D2 guard.
    #[test]
    fn rs2_loopback_guard_accepts_ipv4_and_ipv6_loopback() {
        for addr in ["127.0.0.1", "127.0.0.5", "::1"] {
            let ls = [rest_listener("4000000001", addr)];
            validate_rs2_loopback_binds(&ls)
                .unwrap_or_else(|e| panic!("loopback {addr} must pass: {e}"));
        }
    }

    /// `0.0.0.0` / `::` (UNSPECIFIED, all-interfaces) and routable IPs
    /// are refused — the all-interfaces footgun is correctly closed.
    #[test]
    fn rs2_loopback_guard_refuses_unspecified_and_routable() {
        for addr in ["0.0.0.0", "::", "192.168.1.5", "10.0.0.1"] {
            let ls = [rest_listener("4000000001", addr)];
            let err = validate_rs2_loopback_binds(&ls).expect_err("non-loopback must be refused");
            assert!(
                matches!(err, ListenerBindError::NonLoopbackBind { .. }),
                "addr {addr}: expected NonLoopbackBind, got {err:?}"
            );
        }
    }

    /// A hostname does not parse as `IpAddr` → fail-closed (never a
    /// string compare that could mis-classify `localhost`).
    #[test]
    fn rs2_loopback_guard_rejects_hostname_fail_closed() {
        let ls = [rest_listener("4000000001", "localhost")];
        let err = validate_rs2_loopback_binds(&ls).expect_err("hostname must fail-closed");
        assert!(
            matches!(err, ListenerBindError::UnparseableAddr { .. }),
            "expected UnparseableAddr, got {err:?}"
        );
    }

    /// Non-`RestHttp` listeners (legacy Maria/XML-RPC TCP shells) are
    /// out of RS-2 scope and not subject to the D2 loopback guard.
    #[test]
    fn rs2_loopback_guard_ignores_non_rest_http_listeners() {
        let ls = [ListenerCfg {
            kind: ListenerKind::Maria304Tcp,
            port: 9000,
            driver_id: "drv".to_string(),
            fiscal_number: "4000000001".to_string(),
            listen_addr: "0.0.0.0".to_string(),
        }];
        validate_rs2_loopback_binds(&ls).expect("non-RestHttp must be ignored by the D2 guard");
    }

    /// PR-A iter 1 — parses `[database].secure_db_path` field
    /// (HIGH-AUDIT-01 secure-db hard isolation; W2 plan §3 W2).
    #[test]
    fn parses_secure_db_path_field() {
        let toml = r#"
            app_name = "prro"
            version = "0.1.0"

            [database]
            db_path = "var/prro.db"
            secure_db_path = "var/secure.db"

            [admin_ui]
            enabled = false
            listen = "127.0.0.1:8081"
        "#;
        let cfg = AppConfig::from_toml(toml).expect("parse must succeed");
        assert_eq!(cfg.database.secure_db_path, PathBuf::from("var/secure.db"));
    }

    /// PR-A iter 1 — missing `secure_db_path` is a parse error.
    /// Fail-closed: HIGH-AUDIT-01 requires the operator to explicitly
    /// choose a path so the secure DB never accidentally lands inside
    /// the main DB's directory.  No silent default.
    #[test]
    fn missing_secure_db_path_is_parse_error() {
        let toml = r#"
            app_name = "prro"
            version = "0.1.0"

            [database]
            db_path = "var/prro.db"

            [admin_ui]
            enabled = false
            listen = "127.0.0.1:8081"
        "#;
        let err =
            AppConfig::from_toml(toml).expect_err("must fail without secure_db_path (fail-closed)");
        let msg = err.to_string();
        assert!(
            msg.contains("secure_db_path"),
            "expected error mentioning secure_db_path, got: {msg}"
        );
    }

    const BASE_CFG: &str = r#"
        app_name = "prro"
        version = "0.1.0"

        [database]
        db_path = "var/prro.db"
        secure_db_path = "var/secure.db"

        [admin_ui]
        enabled = false
        listen = "127.0.0.1:8081"
    "#;

    /// RS-1 Piece 1 — a config with no `[supervisor]` section parses and
    /// the supervisor is disabled by default; `require_dps_endpoint`
    /// returns `Ok(None)` so the M1-idle binary boots without a DPS
    /// endpoint (operator refinement: fail-closed ONLY when enabled).
    #[test]
    fn supervisor_absent_defaults_disabled_and_boots() {
        let cfg = AppConfig::from_toml(BASE_CFG).expect("parse must succeed");
        assert!(!cfg.supervisor.enabled, "supervisor disabled by default");
        assert!(cfg.supervisor.dps.endpoint.is_none());
        assert_eq!(
            cfg.supervisor
                .require_dps_endpoint()
                .expect("disabled = Ok"),
            None,
            "disabled supervisor needs no endpoint",
        );
    }

    /// RS-1 Piece 1 — an ENABLED supervisor with no DPS endpoint PARSES
    /// (no parse-time failure, unlike secure_db_path) but fails closed at
    /// supervisor startup.  This is the operator's parse-vs-startup split.
    #[test]
    fn supervisor_enabled_without_endpoint_parses_but_startup_fails() {
        let toml = format!("{BASE_CFG}\n[supervisor]\nenabled = true\n");
        let cfg = AppConfig::from_toml(&toml).expect("parse must succeed (no parse-time fail)");
        assert!(cfg.supervisor.enabled);
        let err = cfg
            .supervisor
            .require_dps_endpoint()
            .expect_err("enabled + no endpoint must fail closed at startup");
        assert!(
            err.to_string().contains("endpoint"),
            "expected endpoint error, got: {err}"
        );
    }

    /// RS-1 Piece 1 — an enabled supervisor with a (whitespace-padded)
    /// endpoint resolves to the trimmed value.
    #[test]
    fn supervisor_enabled_with_endpoint_resolves() {
        let toml = format!(
            "{BASE_CFG}\n[supervisor]\nenabled = true\n[supervisor.dps]\nendpoint = \"  https://cabinet.tax.gov.ua:9443  \"\n"
        );
        let cfg = AppConfig::from_toml(&toml).expect("parse must succeed");
        assert_eq!(
            cfg.supervisor.require_dps_endpoint().expect("Ok"),
            Some("https://cabinet.tax.gov.ua:9443".to_string()),
        );
    }

    /// RS-1 Piece 1 (self-review LOW) — a DISABLED supervisor ignores a
    /// set endpoint: `require_dps_endpoint` short-circuits to `Ok(None)`
    /// so the binary stays M1-idle regardless of `[supervisor.dps]`.
    #[test]
    fn supervisor_disabled_ignores_set_endpoint() {
        let toml = format!(
            "{BASE_CFG}\n[supervisor]\nenabled = false\n[supervisor.dps]\nendpoint = \"https://cabinet.tax.gov.ua:9443\"\n"
        );
        let cfg = AppConfig::from_toml(&toml).expect("parse must succeed");
        assert!(!cfg.supervisor.enabled);
        assert_eq!(
            cfg.supervisor
                .require_dps_endpoint()
                .expect("disabled = Ok(None)"),
            None,
            "disabled supervisor ignores a set endpoint",
        );
    }

    /// RS-1 Piece 1 — DPS request timeout clamps to bounds + reports it.
    #[test]
    fn dps_request_timeout_clamps_out_of_range() {
        let dps = DpsCfg {
            endpoint: None,
            test_endpoint: None,
            command_url: None,
            request_timeout_seconds: 99_999,
        };
        let (clamped, was_clamped) = dps.clamped_request_timeout_seconds();
        assert_eq!(clamped, DPS_REQUEST_TIMEOUT_MAX_SECONDS);
        assert!(was_clamped);
        // Default is in-range and not clamped.
        let (def, def_clamped) = DpsCfg::default().clamped_request_timeout_seconds();
        assert_eq!(def, default_dps_request_timeout_seconds());
        assert!(!def_clamped);
    }

    /// RS-1 Piece 5a — drain-ticker cadence clamps to bounds; the
    /// hand-written Default keeps it in-range whether or not the table is
    /// present.
    #[test]
    fn drain_interval_clamps_and_defaults_in_range() {
        let sup = SupervisorCfg {
            enabled: true,
            dps: DpsCfg::default(),
            drain_interval_seconds: 0,
            shutdown_grace_seconds: default_shutdown_grace_seconds(),
            online_convergence_interval_seconds: default_online_convergence_interval_seconds(),
            auto_z_interval_seconds: default_auto_z_interval_seconds(),
        };
        let (clamped, was_clamped) = sup.clamped_drain_interval_seconds();
        assert_eq!(clamped, DRAIN_INTERVAL_MIN_SECONDS);
        assert!(was_clamped);

        let (def, def_clamped) = SupervisorCfg::default().clamped_drain_interval_seconds();
        assert_eq!(def, default_drain_interval_seconds());
        assert!(!def_clamped);
    }

    /// RS-1 F2 — shutdown grace window clamps to bounds; the hand-written
    /// Default keeps it in-range whether or not the table is present.
    #[test]
    fn shutdown_grace_clamps_and_defaults_in_range() {
        let sup = SupervisorCfg {
            enabled: true,
            dps: DpsCfg::default(),
            drain_interval_seconds: default_drain_interval_seconds(),
            shutdown_grace_seconds: 0,
            online_convergence_interval_seconds: default_online_convergence_interval_seconds(),
            auto_z_interval_seconds: default_auto_z_interval_seconds(),
        };
        let (clamped, was_clamped) = sup.clamped_shutdown_grace_seconds();
        assert_eq!(clamped, SHUTDOWN_GRACE_MIN_SECONDS);
        assert!(was_clamped);

        let too_big = SupervisorCfg {
            enabled: true,
            dps: DpsCfg::default(),
            drain_interval_seconds: default_drain_interval_seconds(),
            shutdown_grace_seconds: 99_999,
            online_convergence_interval_seconds: default_online_convergence_interval_seconds(),
            auto_z_interval_seconds: default_auto_z_interval_seconds(),
        };
        let (clamped, was_clamped) = too_big.clamped_shutdown_grace_seconds();
        assert_eq!(clamped, SHUTDOWN_GRACE_MAX_SECONDS);
        assert!(was_clamped);

        let (def, def_clamped) = SupervisorCfg::default().clamped_shutdown_grace_seconds();
        assert_eq!(def, default_shutdown_grace_seconds());
        assert!(!def_clamped);
    }

    /// B1 — online-convergence tick cadence clamps to bounds; the hand-written
    /// Default keeps it in-range whether or not the table is present.  Mirror
    /// of [`drain_interval_clamps_and_defaults_in_range`] (spec §5 test 9).
    #[test]
    fn online_convergence_interval_clamps_and_defaults_in_range() {
        // Below floor → clamped up to MIN.
        let too_small = SupervisorCfg {
            enabled: true,
            dps: DpsCfg::default(),
            drain_interval_seconds: default_drain_interval_seconds(),
            shutdown_grace_seconds: default_shutdown_grace_seconds(),
            online_convergence_interval_seconds: 1,
            auto_z_interval_seconds: default_auto_z_interval_seconds(),
        };
        let (clamped, was_clamped) = too_small.clamped_online_convergence_interval_seconds();
        assert_eq!(clamped, ONLINE_CONVERGENCE_INTERVAL_MIN_SECONDS);
        assert_eq!(clamped, 15);
        assert!(was_clamped);

        // Above ceiling → clamped down to MAX.
        let too_big = SupervisorCfg {
            enabled: true,
            dps: DpsCfg::default(),
            drain_interval_seconds: default_drain_interval_seconds(),
            shutdown_grace_seconds: default_shutdown_grace_seconds(),
            online_convergence_interval_seconds: 9999,
            auto_z_interval_seconds: default_auto_z_interval_seconds(),
        };
        let (clamped, was_clamped) = too_big.clamped_online_convergence_interval_seconds();
        assert_eq!(clamped, ONLINE_CONVERGENCE_INTERVAL_MAX_SECONDS);
        assert_eq!(clamped, 3600);
        assert!(was_clamped);

        // Default (missing or omitted table) → 60, in range, not clamped.
        let (def, def_clamped) =
            SupervisorCfg::default().clamped_online_convergence_interval_seconds();
        assert_eq!(def, default_online_convergence_interval_seconds());
        assert_eq!(def, 60);
        assert!(!def_clamped);
    }

    /// RS-4 — backup snapshot cadence clamps to bounds; the hand-written
    /// Default keeps it in range whether or not the `[backup]` table is present
    /// (spec test 7).
    #[test]
    fn backup_interval_clamps_and_defaults_in_range() {
        let too_small = BackupCfg {
            interval_seconds: 1,
            ..BackupCfg::default()
        };
        let (clamped, was_clamped) = too_small.clamped_interval_seconds();
        assert_eq!(clamped, BACKUP_INTERVAL_MIN_SECONDS);
        assert_eq!(clamped, 300);
        assert!(was_clamped);

        let too_big = BackupCfg {
            interval_seconds: 999_999,
            ..BackupCfg::default()
        };
        let (clamped, was_clamped) = too_big.clamped_interval_seconds();
        assert_eq!(clamped, BACKUP_INTERVAL_MAX_SECONDS);
        assert_eq!(clamped, 86_400);
        assert!(was_clamped);

        let def = BackupCfg::default();
        let (clamped, def_clamped) = def.clamped_interval_seconds();
        assert_eq!(clamped, default_backup_interval_seconds());
        assert_eq!(clamped, 3600);
        assert!(!def_clamped);

        // Section-absent defaults: enabled + sane retention.
        assert!(def.enabled, "backup is default-enabled");
        assert_eq!(def.dir, std::path::PathBuf::from("var/backups"));
        assert_eq!(def.keep_last, 30);
        assert_eq!(def.max_age_days, 14);
    }

    /// K4 — the PC-clock threshold the whole check judges by, and whether it was clamped (the
    /// service warns when it was): every bound exactly, value AND flag (mutation diff gate:
    /// the whole fn → `(1, _)`, `!=` → `==` on the flag).
    #[test]
    fn clamped_max_skew_seconds_keeps_the_bounds_and_says_when_it_clamped() {
        let at = |max_skew_seconds| {
            ClockCheckCfg {
                max_skew_seconds,
                ..ClockCheckCfg::default()
            }
            .clamped_max_skew_seconds()
        };
        assert_eq!(CLOCK_MAX_SKEW_MIN_SECONDS, 10);
        assert_eq!(CLOCK_MAX_SKEW_MAX_SECONDS, 3600);
        assert_eq!(at(0), (10, true), "below the minimum");
        assert_eq!(at(9), (10, true), "one under the minimum");
        assert_eq!(at(10), (10, false), "at the minimum");
        assert_eq!(at(60), (60, false), "in range");
        assert_eq!(at(3600), (3600, false), "at the maximum");
        assert_eq!(at(3601), (3600, true), "one over the maximum");
        assert_eq!(at(u64::MAX), (3600, true), "far over the maximum");
        assert_eq!(
            ClockCheckCfg::default().clamped_max_skew_seconds(),
            (DEFAULT_CLOCK_MAX_SKEW_SECONDS, false),
            "the default is in range"
        );
    }

    /// K4 — how often the PC clock is checked, and whether it was clamped (the service warns
    /// when it was): every bound exactly, value AND flag (mutation diff gate: the whole fn →
    /// `(1, _)`, `!=` → `==` on the flag).
    #[test]
    fn clock_check_clamped_interval_seconds_keeps_the_bounds_and_says_when_it_clamped() {
        let at = |interval_seconds| {
            ClockCheckCfg {
                interval_seconds,
                ..ClockCheckCfg::default()
            }
            .clamped_interval_seconds()
        };
        assert_eq!(CLOCK_CHECK_INTERVAL_MIN_SECONDS, 300);
        assert_eq!(CLOCK_CHECK_INTERVAL_MAX_SECONDS, 86_400);
        assert_eq!(at(0), (300, true), "below the minimum");
        assert_eq!(at(299), (300, true), "one under the minimum");
        assert_eq!(at(300), (300, false), "at the minimum");
        assert_eq!(at(3600), (3600, false), "in range");
        assert_eq!(at(86_400), (86_400, false), "at the maximum");
        assert_eq!(at(86_401), (86_400, true), "one over the maximum");
        assert_eq!(at(u64::MAX), (86_400, true), "far over the maximum");
        assert_eq!(
            ClockCheckCfg::default().clamped_interval_seconds(),
            (DEFAULT_CLOCK_CHECK_INTERVAL_SECONDS, false),
            "the default is in range"
        );
    }
}
