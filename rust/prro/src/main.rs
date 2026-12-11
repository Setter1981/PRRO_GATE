use clap::{Parser, Subcommand};
use prro::{config::AppConfig, App};
use std::path::PathBuf;
use tokio::signal;

#[derive(Parser, Debug)]
#[command(name = "prro", version, about = "PRRO Gateway")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Print build info and exit.
    Version,
    /// Apply DB migrations (via App::boot) and exit.
    Migrate {
        #[arg(long)]
        config: PathBuf,
    },
    /// Run preflight checks (config, DB, lock, listen) and exit.
    /// With `--live`, also runs FormTest-parity READ-ONLY DPS diagnostics:
    /// key validity, reachability, server state, ledger sync, offline pool.
    Doctor {
        #[arg(long)]
        config: PathBuf,
        /// Run live DPS section (requires PRRO_LIVE_DPS_JKS_PATH +
        /// PRRO_LIVE_DPS_JKS_PASS env vars and --fn).
        #[arg(long)]
        live: bool,
        /// Fiscal number to probe (required when --live is set).
        #[arg(long = "fn")]
        fiscal_number: Option<String>,
        /// DPS endpoint to probe.
        #[arg(long, default_value = "https://cabinet.tax.gov.ua:9443")]
        host: String,
        /// Ask DPS which registers the key (PRRO_LIVE_DPS_JKS_PATH + PRRO_LIVE_DPS_JKS_PASS)
        /// may work with, print them and exit. Read-only; no --fn needed.
        #[arg(long, conflicts_with = "live")]
        registers: bool,
        /// Where DPS answers the registers query.
        #[arg(long, default_value = prro::doctor::live::DEFAULT_REGISTERS_URL)]
        registers_url: String,
    },
    /// The periodic report: the Z reports of the register for the days `--from ..= --to`
    /// (calendar days in Kyiv), summed. Read-only — nothing is sent or written, and it
    /// can be run beside a serving gateway. Prints JSON.
    PeriodReport {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// First day of the period, YYYY-MM-DD.
        #[arg(long)]
        from: chrono::NaiveDate,
        /// Last day of the period (inclusive), YYYY-MM-DD.
        #[arg(long)]
        to: chrono::NaiveDate,
    },
    /// Boot the gateway and serve until SIGINT/SIGTERM.
    Serve {
        #[arg(long)]
        config: PathBuf,
    },
    /// Administrative operations (operator-only intervention paths).
    Admin {
        #[command(subcommand)]
        cmd: AdminCmd,
    },
    /// The gateway as a Windows service: it runs without anybody logged on, starts with
    /// Windows, and is stopped gracefully by the service manager.
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
}

#[derive(Subcommand, Debug)]
enum ServiceCmd {
    /// Register the service (needs an administrator's command prompt). It will start with
    /// Windows and serve as `prro serve --config <config>` does, from the config's folder;
    /// its log goes to `logs\prro-service-YYYY-MM-DD.log` beside the config. The service is
    /// registered, not started: start it with `sc start <name>` or from the Services list.
    Install {
        #[arg(long)]
        config: PathBuf,
        /// The service's name (several gateways on one PC need different names).
        #[arg(long, default_value = prro::runtime::service::DEFAULT_SERVICE_NAME)]
        name: String,
    },
    /// Stop the service gracefully and take it off the list of services (needs an
    /// administrator's command prompt). The databases, the config and the logs stay.
    Uninstall {
        #[arg(long, default_value = prro::runtime::service::DEFAULT_SERVICE_NAME)]
        name: String,
        /// How long to wait for the graceful stop, seconds.
        #[arg(long, default_value_t = 90)]
        wait_seconds: u64,
    },
    /// What the service manager starts. Not for a console: use `prro serve` there.
    Run {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = prro::runtime::service::DEFAULT_SERVICE_NAME)]
        name: String,
    },
}

#[derive(Subcommand, Debug)]
enum AdminCmd {
    /// **M3b W12 Hardening Phase 2a.2 / REC-1 Tier 3 (2026-05-24)** —
    /// reset STOP_MODE for a specific fiscal_number.  Use after
    /// operator-verified resolution of the root cause that triggered
    /// auto-escalation (50+ consecutive Hold ticks per Tier 2).
    ///
    /// Atomic: CAS node_state.mode STOP_MODE → GOING_ONLINE when an
    /// offline session is still to be drained, else → ONLINE + reset
    /// consecutive_holds for all held docs on FN + emit Critical audit
    /// ADMIN_STOP_MODE_RESET.  Refuses if current mode != STOP_MODE
    /// (operator wrong-command guard).
    ResetStopMode {
        #[arg(long)]
        config: PathBuf,
        /// Fiscal number that escalated to STOP_MODE (must match a
        /// row in `node_state`).
        #[arg(long)]
        fiscal_number: String,
        /// Operator-supplied non-empty description for forensic audit
        /// trail.  Required (rejected if empty/whitespace).  Example:
        /// "DPS connectivity restored 2026-05-24T10:30 UTC; verified ping OK".
        #[arg(long)]
        reason: String,
    },

    /// Ask the tax service again for a register the boot tip guard BLOCKED on a tip mismatch,
    /// and lift the block if its latest check is our tip (by number, or by content — e.g. a
    /// request for offline codes). The service must be stopped. Uses the register's own key
    /// and tax-service address, as the service does. A real divergence stays BLOCKED
    /// (`ADMIN_TIP_BLOCK_KEPT`, non-zero exit).
    RecheckTip {
        #[arg(long)]
        config: PathBuf,
        /// The blocked register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// Ask the tax service's command API about a register — READ-ONLY, nothing changes there or
    /// here — and print the typed answer as JSON (`{"outcome": ..., "answer": ...}`). The
    /// service must be stopped. The question is signed by the register's own key. A register in
    /// test (demo) mode is never asked about at the production address: it prints the demo
    /// explanation and exits 0. Exit 0 when the tax service answered (incl. "not found" /
    /// "not registered"); 75 when it could not be asked; 65 when its answer could not be read.
    DpsQuery {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
        /// Where the command API answers.
        #[arg(long, default_value = prro::transports::dps_cmd::DEFAULT_COMMAND_URL)]
        url: String,
        /// Send the body gzip-compressed, as the tax service's own client does.
        #[arg(long)]
        gzip: bool,
        #[command(subcommand)]
        query: DpsQueryCmd,
    },

    /// Ask the tax service about a held send (a lost answer or `-3`) and resolve it the way the
    /// service does every minute: `Accepted` when the tax service's latest check is provably our
    /// held document (by content), otherwise the hold stays for the operator. Never re-sends.
    /// The service must be stopped. Exit 0 when resolved or nothing is held; 65 when kept.
    CheckHeld {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// B1 (part 2, §4.1) — resolve an `OUTCOME_OBSERVED + PENDING_APPLY` delivery reservation
    /// held under STOP_MODE.  The counterpart to the `reset-stop-mode` B1 guard: it completes
    /// the reservation with the operator's typed resolution (issuing / manual-terminating the
    /// doc), clears the active pointer, and releases the node out of STOP_MODE — one atomic
    /// envelope.  Refuses (nothing mutated) on stale authority / origin / fork-guard breach, or
    /// if the named `--fiscal-number` does not own the reservation.
    ResolveOperatorPending {
        #[arg(long)]
        config: PathBuf,
        /// Fiscal number that owns the held reservation (cross-checked).
        #[arg(long)]
        fiscal_number: String,
        /// Reservation id — 32 hex characters (16 bytes), from the forensic audit / logs.
        #[arg(long)]
        reservation_id: String,
        /// One of: `accepted` | `not-accepted` | `not-accepted-offline` | `mac-reseed`.
        #[arg(long)]
        resolution: String,
        /// The DPS-observed fiscal number — REQUIRED when `--resolution accepted`.
        #[arg(long)]
        accepted_fiscal_number: Option<String>,
        /// The corrected chain seed — 64 hex characters (32 bytes); REQUIRED when
        /// `--resolution mac-reseed`.
        #[arg(long)]
        mac_seed: Option<String>,
    },

    /// A′.3 PR-O1 — operator GO_OFFLINE.  Flips node mode ONLINE→OFFLINE and
    /// opens an OFFLINE session atomically (one envelope).  Gated behind
    /// `FULL_OFFLINE_SURFACE_READY`: fails closed until A′.3 O2 lands the
    /// drain path (ship-together — opening the door without drain would
    /// strand the offline backlog).
    GoOffline {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// Operator-supplied non-empty description for the forensic audit trail.
        #[arg(long)]
        reason: String,
    },

    /// A′.3 PR-O1 — operator GO_ONLINE.  Flips node mode
    /// OFFLINE|GOING_OFFLINE→GOING_ONLINE; drain convergence to ONLINE follows
    /// via the supervisor (O2).  Gated like GO_OFFLINE.
    GoOnline {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        reason: String,
    },

    /// A′.3 PR-O1 (STOP-O1 (b)) — manually seed a range of offline codes for
    /// the pilot drill.  ⚠️ Seed ONLY real DPS-issued ranges for this FN
    /// (from the DPS cabinet / prior provisioning); invented codes cascade
    /// into RMR escalations on drain.  Pilot-drill affordance, not permanent.
    SeedCodes {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// First code_lnd (inclusive), >= 1.
        #[arg(long)]
        first: i64,
        /// Last code_lnd (inclusive), >= first.
        #[arg(long)]
        last: i64,
        #[arg(long)]
        reason: String,
    },

    /// T=112 C5 — manually trigger one T=112 DPS offline-code replenish.
    ///
    /// Boots the App (acquires singleton lock — **stop `prro serve` first**),
    /// loads the JKS signing key from PRRO_LIVE_DPS_JKS_PATH /
    /// PRRO_LIVE_DPS_JKS_PASS, connects to DPS, and calls
    /// OfflineCodeReplenishService::replenish for the given FN.
    ///
    /// Prints codes_received / inserted / deduped / new_seed_hex and the
    /// request_xml (no secrets — FN/TN are public fiscal identifiers).
    RequestOfflineCodes {
        #[arg(long)]
        config: PathBuf,
        /// Fiscal number (e.g. 4000162280).
        #[arg(long = "fn")]
        fiscal_number: String,
        /// Number of codes to request (default: FN's max_offline_codes from
        /// fiscal_number_config, fall-back to 1 if unset/0).
        #[arg(long)]
        size: Option<u32>,
        /// DPS endpoint URL.
        #[arg(long, default_value = "https://cabinet.tax.gov.ua:9443")]
        host: String,
        /// Document index (1-based; usually 1 for the first batch).
        #[arg(long, default_value_t = 1)]
        di: u32,
    },

    /// W2 — register a cashier (operator) and bind their EDS key to a
    /// fiscal number.  Inserts a row into the secure DB's `operators`
    /// table.  Password is acquired interactively: TTY mode requires
    /// double-entry confirmation; non-TTY mode reads a single line
    /// from stdin (CI / scripted use).
    AddOperator {
        #[arg(long)]
        config: PathBuf,
        /// Cashier identifier — typically the cashier's INN.
        #[arg(long)]
        inn: String,
        /// Human-readable cashier name (forensic trail).
        #[arg(long)]
        name: String,
        /// Filesystem path to the cashier's `.dat` / `.jks` EDS carrier.
        #[arg(long)]
        key_path: String,
        /// Fiscal number to bind the cashier to.  Must exist in
        /// `fiscal_number_config` (main DB) — pre-INSERT check
        /// surfaces a clean error rather than letting the boot-time
        /// `OPERATOR_ORPHAN_FN` audit catch the typo hours later.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// Point an operator at the place its key file now lives — for a key that MOVED (another
    /// folder or drive, a database carried to another computer). The file must open with the
    /// password already stored for the operator and, if the old file is still readable, be
    /// the same key. Does not replace the key, the cashier or the password. Stop the service
    /// first.
    /// Put the databases back from snapshots made by the gateway's backups. Stop the
    /// service first. Each snapshot is checked before anything is touched (intact, the
    /// right kind of database, not from a newer version); the current files are renamed
    /// beside themselves (`….before-restore-<time>`), never deleted. When the service
    /// starts again it checks each register against the tax service: a register restored
    /// to an older state than the service holds comes up BLOCKED (see the backup runbook).
    RestoreBackup {
        #[arg(long)]
        config: PathBuf,
        /// The snapshot of the main database (`main-YYYYMMDD-HHMMSS-….db`).
        #[arg(long)]
        main: PathBuf,
        /// The snapshot of the secure database closest in time to it
        /// (`secure-YYYYMMDD-HHMMSS-….db`); without it the secure database is left as it is.
        #[arg(long)]
        secure: Option<PathBuf>,
    },
    SetOperatorKeyPath {
        #[arg(long)]
        config: PathBuf,
        /// The operator whose key moved (the INN it was registered with).
        #[arg(long)]
        inn: String,
        /// Where the key file is now.
        #[arg(long)]
        key_path: String,
        /// The register the operator works on.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    // ─── W4-Z0 piece 8c — per-FN config management ─────────────────
    /// W4-Z0 — add a tax group for a fiscal number.
    AddTaxGroup {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        tx_num: i64,
        #[arg(long)]
        letter: String,
        #[arg(long, default_value_t = 0.0)]
        dtpr: f64,
        #[arg(long, default_value_t = 0.0)]
        txpr: f64,
        #[arg(long, default_value_t = 0)]
        txal: i64,
    },
    /// W4-Z0 — update rate fields of an existing tax group.
    UpdateTaxRate {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        tx_num: i64,
        #[arg(long)]
        dtpr: Option<f64>,
        #[arg(long)]
        txpr: Option<f64>,
        #[arg(long)]
        txal: Option<i64>,
    },
    /// W4-Z0 — soft-delete a tax group.
    RemoveTaxGroup {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        tx_num: i64,
    },
    /// W4-Z0 — list active tax groups for a fiscal number.
    ListTaxGroups {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// W4-Z0 — add a payment method.
    AddPayment {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        pay_index: i64,
        #[arg(long)]
        name: String,
        /// 1 = cash, 0 = cashless.  Default cashless.
        #[arg(long, default_value_t = false)]
        cash: bool,
    },
    /// W4-Z0 — update a payment method.
    UpdatePayment {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        pay_index: i64,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        cash: Option<bool>,
    },
    /// W4-Z0 — soft-delete a payment method.
    RemovePayment {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        pay_index: i64,
    },
    /// W4-Z0 — list active payment methods.
    ListPayments {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// W4-Z0 — set a per-FN integration flag.
    SetFlag {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        value: String,
    },
    /// W4-Z0 — convenience alias for the Національний чек toggle
    /// (`useecheckmegovua` flag).
    SetNationalReceipt {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        enabled: bool,
    },
    /// W4-Z0 — list all flags set for a fiscal number.
    ListFlags {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// W4-Z0 — add a driver→canonical TX number mapping.
    AddDriverMapping {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        driver_id: String,
        #[arg(long)]
        driver_number: i64,
        #[arg(long)]
        canonical: i64,
        #[arg(long)]
        letter: Option<String>,
    },
    /// W4-Z0 — update an existing driver mapping's canonical TX number.
    UpdateDriverMapping {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        driver_id: String,
        #[arg(long)]
        driver_number: i64,
        #[arg(long)]
        canonical: i64,
    },
    /// W4-Z0 — soft-delete a driver mapping.
    RemoveDriverMapping {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        driver_id: String,
        #[arg(long)]
        driver_number: i64,
    },
    /// W4-Z0 — list active driver mappings for a vendor.
    ListDriverMappings {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        driver_id: String,
    },

    /// W4-Z0 — set per-FN outgress profile (FSCO_ZZD | EVPZ_DPS).
    SetOutgressProfile {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        #[arg(long)]
        profile: String,
    },
    /// W4-Z0 — show per-FN outgress profile.
    ShowOutgressProfile {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// Pilot stand — register a fiscal number (first install).  Inserts the
    /// `fiscal_number_config` row that `add-operator`, `bootstrap-defaults` and the
    /// ingress listener all require.  Run it BEFORE `add-operator`.
    AddFn {
        #[arg(long)]
        config: PathBuf,
        /// Fiscal number — exactly 10 digits.
        #[arg(long = "fn")]
        fiscal_number: String,
        /// Tax number of the business (ЄДРПОУ / РНОКПП) — 8 to 12 digits.
        #[arg(long)]
        tax_number: String,
        /// `test` or `prod`.  Required: there is no default, the choice is explicit.
        #[arg(long)]
        fiscal_mode: String,
        /// VAT payer INN — exactly 12 digits; omit for a non-VAT payer.
        #[arg(long)]
        vat_payer_inn: Option<String>,
        #[arg(long)]
        org_name: Option<String>,
        #[arg(long)]
        point_name: Option<String>,
        #[arg(long)]
        org_address: Option<String>,
        /// Forbid offline mode for this register (offline is allowed by default).
        #[arg(long, default_value_t = false)]
        no_offline: bool,
        #[arg(long, default_value_t = false)]
        national_check: bool,
        #[arg(long, default_value_t = false)]
        tsp: bool,
        #[arg(long, default_value_t = 0)]
        min_offline_codes: i64,
        #[arg(long, default_value_t = 0)]
        max_offline_codes: i64,
    },
    /// Change a register's offline settings: may it work offline, and its own minimum /
    /// batch of offline codes (0 — the gateway's `[offline]` numbers). Only the values given
    /// change. Runs beside a serving gateway, which reads them at its next look.
    SetOffline {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// `true` — the register may work offline; `false` — it may not.
        #[arg(long)]
        offline_enabled: Option<bool>,
        #[arg(long)]
        min_offline_codes: Option<i64>,
        #[arg(long)]
        max_offline_codes: Option<i64>,
    },
    /// W4-Z0 — explicit per-FN defaults bootstrap (recovery from
    /// failed `add-operator` bootstrap, or operator-driven re-seed).
    BootstrapDefaults {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
    },
}

/// What `prro admin dps-query` asks the tax service's command API.
#[derive(Subcommand, Debug)]
enum DpsQueryCmd {
    /// The register's state (`TransactionsRegistrarState`).
    State {
        #[arg(long)]
        offline_session_id: Option<i64>,
        #[arg(long)]
        offline_seed: Option<i64>,
    },
    /// What the tax service holds under a local number (`DocumentInfoByLocalNum`).
    Doc {
        #[arg(long)]
        local: i64,
    },
    /// A shift's documents (`Documents`).
    Docs {
        #[arg(long)]
        shift_id: Option<String>,
        #[arg(long)]
        open_shift_fiscal_num: Option<String>,
    },
    /// The shifts of a period (`Shifts`), e.g. `--from 2026-12-01T00:00:00.000+02:00`.
    Shifts {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    /// The last shift's totals (`LastShiftTotals`).
    Totals,
    /// The tax service's clock (`ServerState`).
    ServerTime,
    /// The places of business and registers of the register's key (`Objects`).
    Objects,
    /// The cashiers (`Operators`).
    Operators,
}

impl DpsQueryCmd {
    fn into_query(self) -> prro::admin::DpsQuery {
        use prro::admin::DpsQuery;
        match self {
            DpsQueryCmd::State {
                offline_session_id,
                offline_seed,
            } => DpsQuery::State {
                offline_session_id,
                offline_seed,
            },
            DpsQueryCmd::Doc { local } => DpsQuery::Doc { local },
            DpsQueryCmd::Docs {
                shift_id,
                open_shift_fiscal_num,
            } => DpsQuery::Docs {
                shift_id,
                open_shift_fiscal_num,
            },
            DpsQueryCmd::Shifts { from, to } => DpsQuery::Shifts { from, to },
            DpsQueryCmd::Totals => DpsQuery::Totals,
            DpsQueryCmd::ServerTime => DpsQuery::ServerTime,
            DpsQueryCmd::Objects => DpsQuery::Objects,
            DpsQueryCmd::Operators => DpsQuery::Operators,
        }
    }
}

/// Read config file → parse → boot.  On any `BootError`, prints the
/// `Display`-formatted error to stderr and `std::process::exit`s with
/// the variant's BSD sysexits code (per W9 freeze §5.5; W9.1 review
/// LOW 2: return signature is plain `App` because the Err arm never
/// returns — caller can use the return value directly without `?`).
///
/// **Hard-exit note (W9.1 review NIT 1):** `std::process::exit` is
/// called from inside the tokio runtime.  This is intentional for
/// fail-closed boot — no traffic has been accepted yet, no async
/// drains are needed; an immediate exit is correct.  Future
/// graceful-shutdown paths (post-serve) live elsewhere and use
/// signal-driven drains, NOT this helper.
async fn boot_from_path_or_exit(config: &std::path::Path) -> App {
    let result = (|| -> Result<AppConfig, prro::BootError> {
        let text = std::fs::read_to_string(config)?;
        AppConfig::from_toml(&text).map_err(|e| prro::BootError::ConfigParse(e.to_string()))
    })();
    let cfg = match result {
        Ok(cfg) => cfg,
        Err(boot_err) => {
            eprintln!("prro: {boot_err}");
            std::process::exit(boot_err.exit_code());
        }
    };
    match App::boot(cfg).await {
        Ok(app) => app,
        Err(boot_err) => {
            eprintln!("prro: boot failed: {boot_err}");
            std::process::exit(boot_err.exit_code());
        }
    }
}

/// As [`boot_from_path_or_exit`], for the Windows service: the caller records the failure
/// in the log and reports the service as stopped — a service has no console to print to.
#[cfg(windows)]
async fn boot_from_path(config: &std::path::Path) -> Result<App, prro::BootError> {
    let text = std::fs::read_to_string(config)?;
    let cfg =
        AppConfig::from_toml(&text).map_err(|e| prro::BootError::ConfigParse(e.to_string()))?;
    App::boot(cfg).await
}

/// Wait for a graceful-shutdown signal.
///
/// On Unix, return on either SIGINT or SIGTERM (systemd / docker stop default).
/// On Windows, only Ctrl-C is supported via tokio::signal — SIGTERM has no
/// equivalent there, so the function reduces to ctrl_c().
async fn await_shutdown_signal() -> anyhow::Result<&'static str> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = signal::ctrl_c() => Ok("SIGINT"),
            _ = term.recv()      => Ok("SIGTERM"),
        }
    }
    #[cfg(not(unix))]
    {
        signal::ctrl_c().await?;
        Ok("Ctrl-C")
    }
}

/// Parse an exact-length hex string into `[u8; N]` (N bytes ⇒ 2·N hex characters). Used by the
/// `resolve-operator-pending` admin command for the reservation id + optional MAC seed.
fn parse_hex_fixed<const N: usize>(s: &str, what: &str) -> Result<[u8; N], String> {
    let s = s.trim();
    if s.len() != N * 2 {
        return Err(format!(
            "{what} must be {} hex characters ({N} bytes), got {}",
            N * 2,
            s.len()
        ));
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("{what} contains a non-hex character"))?;
    }
    Ok(out)
}

/// Build the typed `OperatorResolution` from the CLI `--resolution` kind + optional payload args.
fn build_operator_resolution(
    kind: &str,
    accepted_fiscal_number: Option<&str>,
    mac_seed: Option<&str>,
) -> Result<prro::db::repositories::delivery_reservation::OperatorResolution, String> {
    use prro::db::repositories::delivery_reservation::OperatorResolution;
    match kind.trim().to_ascii_lowercase().as_str() {
        "accepted" => {
            let f = accepted_fiscal_number
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("--resolution accepted requires a non-empty --accepted-fiscal-number")?;
            Ok(OperatorResolution::Accepted {
                fiscal_number: f.to_string(),
            })
        }
        "not-accepted" => Ok(OperatorResolution::NotAccepted),
        "not-accepted-offline" => Ok(OperatorResolution::NotAcceptedOffline),
        "mac-reseed" => {
            let hex = mac_seed
                .ok_or("--resolution mac-reseed requires --mac-seed (64 hex characters)")?;
            let seed = parse_hex_fixed::<32>(hex, "--mac-seed")?;
            Ok(OperatorResolution::MacReseed { seed })
        }
        other => Err(format!(
            "unknown --resolution {other:?} (expected: accepted | not-accepted | \
             not-accepted-offline | mac-reseed)"
        )),
    }
}

/// Boot and serve until `stop` resolves — what `prro serve` does in a console and what the
/// Windows service does under the service manager.
async fn serve(app: App, stop: impl std::future::Future<Output = ()> + Send) -> anyhow::Result<()> {
    if app.config().supervisor.enabled {
        // RS-1 M3 — runtime supervisor (composition root + boot
        // recovery + drain/probe loops).  Gated by config; default
        // off → the M1-idle branch below, byte-identical to before.
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            "prro starting (M3 — supervisor enabled)"
        );
        prro::runtime::supervisor::run(app, stop).await
    } else {
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            "prro listening (M1 — idle; supervisor disabled)"
        );
        stop.await;
        drop(app);
        Ok(())
    }
}

/// `prro service install | uninstall` — registering the service with Windows.
fn service_setup(cmd: ServiceCmd) -> Result<String, prro::runtime::service::ServiceError> {
    use prro::runtime::service;
    #[cfg(windows)]
    {
        match cmd {
            ServiceCmd::Install { config, name } => {
                let layout = service::layout(&config)?;
                let exe = std::env::current_exe()
                    .map_err(|e| service::ServiceError::Other(e.to_string()))?;
                service::windows::install(&name, &exe, &layout)?;
                Ok(format!(
                    "SERVICE_INSTALLED OK name={name} config={} log={}\n\
                     It starts with Windows. Start it now: sc start {name}",
                    layout.config.display(),
                    layout.log_dir.display()
                ))
            }
            ServiceCmd::Uninstall { name, wait_seconds } => {
                service::windows::uninstall(&name, std::time::Duration::from_secs(wait_seconds))?;
                Ok(format!(
                    "SERVICE_UNINSTALLED OK name={name}\n\
                     The databases, the config and the logs were not touched."
                ))
            }
            ServiceCmd::Run { .. } => Err(service::ServiceError::NotStartedByServiceManager),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
        Err(service::ServiceError::NotWindows)
    }
}

/// `prro service run` — this process is the service. Everything it would print goes to the
/// day's log file beside the config.
#[cfg(windows)]
fn run_as_service(
    config: PathBuf,
    name: String,
) -> Result<(), prro::runtime::service::ServiceError> {
    use prro::runtime::service;
    let layout = service::layout(&config)?;
    // The config's relative paths mean what they mean for `prro serve` run from its folder.
    std::env::set_current_dir(&layout.home)
        .map_err(|e| service::ServiceError::Other(format!("{}: {e}", layout.home.display())))?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_writer(service::log::DailyLog::new(
            layout.log_dir.clone(),
            service::LOG_PREFIX,
            service::LOG_KEEP_DAYS,
        ))
        .init();
    let config = layout.config.clone();
    // What the service manager is told a stop may take: the gateway's own grace window is
    // read from the config once it is loaded; before that, a generous fixed figure.
    let stop_wait = std::time::Duration::from_secs(120);
    let service_name = name.clone();
    service::windows::run(&name, stop_wait, move |stop| {
        tracing::info!(service = %service_name, config = %config.display(), "service starting");
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!(%error, "could not start the async runtime");
                return 1;
            }
        };
        let code = runtime.block_on(async {
            let app = match boot_from_path(&config).await {
                Ok(app) => app,
                Err(boot_err) => {
                    tracing::error!(error = %boot_err, "boot failed; the service stops");
                    return u32::try_from(boot_err.exit_code()).unwrap_or(1).max(1);
                }
            };
            match serve(app, stop.wait()).await {
                Ok(()) => 0,
                Err(error) => {
                    tracing::error!(error = %format!("{error:#}"), "the gateway stopped with an error");
                    1
                }
            }
        });
        tracing::info!(exit_code = code, "service stopped");
        code
    })
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // The service is handed to the Windows service manager before any async runtime exists
    // (its dispatcher owns the calling thread), and logs to a file, not to a console.
    #[cfg(windows)]
    let cli = match cli {
        Cli {
            cmd: Cmd::Service {
                cmd: ServiceCmd::Run { config, name },
            },
        } => {
            if let Err(error) = run_as_service(config, name) {
                eprintln!("prro service run: {error}");
                std::process::exit(1);
            }
            return Ok(());
        }
        other => other,
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(cli))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.cmd {
        Cmd::Version => {
            println!("prro {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Cmd::Migrate { config } => {
            // W9.1 review LOW 2 + LOW 3 fix: single consolidated helper
            // reads config + parses + boots, with BootError → sysexits
            // mapping covering config-read / parse / DB-integrity paths
            // symmetrically.
            let _app = boot_from_path_or_exit(&config).await;
            tracing::info!("migrations applied");
            Ok(())
        }
        Cmd::Doctor {
            config,
            live,
            fiscal_number,
            host,
            registers,
            registers_url,
        } => {
            if registers {
                return prro::doctor::run_registers(&config, &registers_url).await;
            }
            let live_args = if live {
                let fn_str = fiscal_number
                    .ok_or_else(|| anyhow::anyhow!("--fn <FN> is required when --live is set"))?;
                Some(prro::doctor::LiveArgs {
                    fiscal_number: fn_str,
                    host,
                })
            } else {
                None
            };
            prro::doctor::run(&config, live_args).await
        }
        Cmd::PeriodReport {
            config,
            fiscal_number,
            from,
            to,
        } => {
            let text = std::fs::read_to_string(&config)?;
            let cfg = prro::config::AppConfig::from_toml(&text)?;
            // No lock and no migration: a plain read beside a serving gateway.
            let pool = prro::db::open_pool_no_migrate(&cfg.database.db_path).await?;
            let report =
                prro::services::period_report::period_report(&pool, &fiscal_number, from, to)
                    .await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Cmd::Serve { config } => {
            let app = boot_from_path_or_exit(&config).await;
            let shutdown = async {
                match await_shutdown_signal().await {
                    Ok(sig) => tracing::info!(signal = sig, "shutting down"),
                    Err(e) => {
                        tracing::error!(error = %e, "signal wait failed; shutting down")
                    }
                }
            };
            serve(app, shutdown).await
        }
        Cmd::Service { cmd } => match service_setup(cmd) {
            Ok(done) => {
                println!("{done}");
                Ok(())
            }
            Err(error) => {
                eprintln!("prro service: {error}");
                std::process::exit(1);
            }
        },
        Cmd::Admin { cmd } => match cmd {
            AdminCmd::ResetStopMode {
                config,
                fiscal_number,
                reason,
            } => match prro::admin::run_reset_stop_mode(&config, &fiscal_number, &reason).await {
                Ok(outcome) => {
                    println!(
                        "ADMIN_STOP_MODE_RESET OK fiscal_number={} mode_after={} docs_reset_count={}",
                        outcome.fiscal_number, outcome.mode_after, outcome.docs_reset_count
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin reset-stop-mode: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::RecheckTip {
                config,
                fiscal_number,
            } => match prro::admin::run_recheck_tip(&config, &fiscal_number).await {
                Ok(prro::admin::RecheckTipOutcome::Lifted {
                    fiscal_number,
                    expected_server_fiscal_no,
                    dps_last_chk_id,
                    matched_by,
                    mode_after,
                }) => {
                    println!(
                        "ADMIN_RECHECK_TIP OK fiscal_number={fiscal_number} \
                         expected_server_fiscal_no={expected_server_fiscal_no} \
                         dps_last_chk_id={dps_last_chk_id} matched_by={matched_by} \
                         mode_after={mode_after}"
                    );
                    Ok(())
                }
                Ok(prro::admin::RecheckTipOutcome::Kept {
                    fiscal_number,
                    expected_server_fiscal_no,
                    dps_last_chk_id,
                }) => {
                    println!(
                        "ADMIN_RECHECK_TIP KEPT fiscal_number={fiscal_number} \
                         expected_server_fiscal_no={expected_server_fiscal_no} \
                         dps_last_chk_id={dps_last_chk_id} — the tax service's latest check is \
                         not our tip; the register stays BLOCKED"
                    );
                    // EX_DATAERR: the tax service's tip does not match the ledger.
                    std::process::exit(65);
                }
                Err(err) => {
                    eprintln!("prro admin recheck-tip: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::DpsQuery {
                config,
                fiscal_number,
                url,
                gzip,
                query,
            } => {
                use prro::transports::dps_cmd::CommandClientSettings;
                let settings = CommandClientSettings {
                    gzip,
                    ..CommandClientSettings::new(url)
                };
                match prro::admin::run_dps_query(
                    &config,
                    &fiscal_number,
                    &query.into_query(),
                    settings,
                )
                .await
                {
                    Ok(outcome) => {
                        let json = outcome.to_json();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json)
                                .unwrap_or_else(|_| json.to_string())
                        );
                        match prro::admin::dps_query_exit_code(&outcome) {
                            0 => Ok(()),
                            code => std::process::exit(code),
                        }
                    }
                    Err(err) => {
                        eprintln!("prro admin dps-query: {err}");
                        std::process::exit(err.exit_code());
                    }
                }
            }
            AdminCmd::CheckHeld {
                config,
                fiscal_number,
            } => {
                use prro::services::reconciliation::held_resolution::HeldOutcome;
                match prro::admin::run_check_held(&config, &fiscal_number).await {
                    Ok(prro::admin::CheckHeldOutcome::NothingHeld { fiscal_number }) => {
                        println!("ADMIN_CHECK_HELD NOTHING_HELD fiscal_number={fiscal_number}");
                        Ok(())
                    }
                    Ok(prro::admin::CheckHeldOutcome::Ran {
                        fiscal_number,
                        resolution,
                    }) => match resolution.outcome {
                        HeldOutcome::Accepted {
                            server_fiscal_no,
                            document_state,
                        } => {
                            println!(
                                "ADMIN_CHECK_HELD ACCEPTED fiscal_number={fiscal_number} \
                                 lnd={} server_fiscal_no={server_fiscal_no} \
                                 document_state={document_state}",
                                resolution.evidence.lnd
                            );
                            Ok(())
                        }
                        other => {
                            println!(
                                "ADMIN_CHECK_HELD KEPT fiscal_number={fiscal_number} lnd={} \
                                 probe={:?} outcome={other:?} — the hold stays for the operator",
                                resolution.evidence.lnd, resolution.evidence.verdict
                            );
                            std::process::exit(65);
                        }
                    },
                    Err(err) => {
                        eprintln!("prro admin check-held: {err}");
                        std::process::exit(err.exit_code());
                    }
                }
            }
            AdminCmd::ResolveOperatorPending {
                config,
                fiscal_number,
                reservation_id,
                resolution,
                accepted_fiscal_number,
                mac_seed,
            } => {
                let res_id = match parse_hex_fixed::<16>(&reservation_id, "--reservation-id") {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("prro admin resolve-operator-pending: {e}");
                        std::process::exit(64);
                    }
                };
                let resolution = match build_operator_resolution(
                    &resolution,
                    accepted_fiscal_number.as_deref(),
                    mac_seed.as_deref(),
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("prro admin resolve-operator-pending: {e}");
                        std::process::exit(64);
                    }
                };
                match prro::admin::run_resolve_operator_pending(
                    &config,
                    &fiscal_number,
                    res_id,
                    resolution,
                )
                .await
                {
                    Ok(o) => {
                        println!(
                            "ADMIN_RESOLVE_OPERATOR_PENDING OK fiscal_number={} reservation_id={} \
                             applied={} mode_target={} seed_advanced={} server_fiscal_no={} \
                             cancelled_cohort={} orphaned_shift_escalated={} \
                             document_state_after={}",
                            o.fiscal_number,
                            o.reservation_id_hex,
                            o.applied,
                            o.mode_target,
                            o.seed_advanced,
                            o.server_fiscal_no.as_deref().unwrap_or("-"),
                            o.cancelled_cohort_count,
                            o.orphaned_shift_escalated,
                            o.document_state_after.as_deref().unwrap_or("-"),
                        );
                        if o.accepted_but_unconfirmed() {
                            eprintln!(
                                "prro admin resolve-operator-pending: the accepted document could \
                                 not be confirmed with the tax service now; the service confirms \
                                 it once it runs"
                            );
                        }
                        Ok(())
                    }
                    Err(err) => {
                        eprintln!("prro admin resolve-operator-pending: {err}");
                        std::process::exit(err.exit_code());
                    }
                }
            }
            AdminCmd::GoOffline {
                config,
                fiscal_number,
                reason,
            } => match prro::admin::run_go_offline(&config, &fiscal_number, &reason).await {
                Ok(o) => {
                    println!(
                        "ADMIN_GO_OFFLINE OK fiscal_number={} offline_session_id={}",
                        o.fiscal_number, o.offline_session_id
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin go-offline: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::GoOnline {
                config,
                fiscal_number,
                reason,
            } => match prro::admin::run_go_online(&config, &fiscal_number, &reason).await {
                Ok(o) => {
                    println!("ADMIN_GO_ONLINE OK fiscal_number={}", o.fiscal_number);
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin go-online: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::SeedCodes {
                config,
                fiscal_number,
                first,
                last,
                reason,
            } => match prro::admin::run_seed_offline_codes(
                &config,
                &fiscal_number,
                first,
                last,
                &reason,
            )
            .await
            {
                Ok(o) => {
                    println!(
                        "ADMIN_SEED_OFFLINE_CODES OK fiscal_number={} first={} last={} inserted={}",
                        o.fiscal_number, o.first_lnd, o.last_lnd, o.inserted_count
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin seed-codes: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::RequestOfflineCodes {
                config,
                fiscal_number,
                size,
                host,
                di,
            } => match prro::admin::run_request_offline_codes(
                &config,
                &fiscal_number,
                size,
                &host,
                di,
            )
            .await
            {
                Ok(o) => {
                    // Echo request_xml for audit (no secrets; FN/TN are public).
                    println!("ADMIN_REQUEST_OFFLINE_CODES request_xml={}", o.request_xml);
                    println!(
                        "ADMIN_REQUEST_OFFLINE_CODES OK \
                         fiscal_number={} tax_number={} \
                         codes_received={} inserted={} deduped={} \
                         new_seed_hex={}",
                        o.fiscal_number,
                        o.tax_number,
                        o.codes_received,
                        o.inserted,
                        o.deduped,
                        o.new_seed_hex,
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin request-offline-codes: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::RestoreBackup {
                config,
                main,
                secure,
            } => match prro::admin::run_restore_backup(&config, &main, secure.as_deref()).await {
                Ok(restored) => {
                    for r in &restored {
                        println!(
                            "ADMIN_BACKUP_RESTORED OK database={:?} from={} to={} schema={}",
                            r.kind,
                            r.snapshot.display(),
                            r.live.display(),
                            r.schema_version
                        );
                        for kept in &r.set_aside {
                            println!("  the previous file is kept as {}", kept.display());
                        }
                    }
                    println!(
                        "Start the service: it checks each register against the tax service \
                         before trading (a register behind the service comes up BLOCKED)."
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin restore-backup: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::SetOperatorKeyPath {
                config,
                inn,
                key_path,
                fiscal_number,
            } => {
                match prro::admin::run_set_operator_key_path(&config, inn, key_path, fiscal_number)
                    .await
                {
                    Ok(o) => {
                        println!(
                        "ADMIN_OPERATOR_KEY_PATH OK fiscal_number={} changed={} same_key_verified={} \
                         valid_to={} old_key_path={:?} new_key_path={:?}",
                        o.fiscal_number,
                        o.changed,
                        o.same_key_verified,
                        o.valid_to
                            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                            .unwrap_or_else(|| "-".to_string()),
                        o.old_key_path,
                        o.new_key_path,
                    );
                        Ok(())
                    }
                    Err(err) => {
                        eprintln!("prro admin set-operator-key-path: {err}");
                        std::process::exit(err.exit_code());
                    }
                }
            }
            AdminCmd::AddOperator {
                config,
                inn,
                name,
                key_path,
                fiscal_number,
            } => match prro::admin::run_add_operator(
                &config,
                inn,
                name,
                key_path,
                fiscal_number.clone(),
            )
            .await
            {
                Ok(()) => {
                    println!("ADMIN_OPERATOR_REGISTERED OK fiscal_number={fiscal_number}");
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin add-operator: {err}");
                    std::process::exit(err.exit_code());
                }
            },

            // ─── W4-Z0 piece 8c — config management ───────────────
            AdminCmd::AddTaxGroup {
                config,
                fiscal_number,
                tx_num,
                letter,
                dtpr,
                txpr,
                txal,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_add_tax_group(
                    &config,
                    fiscal_number,
                    tx_num,
                    letter,
                    dtpr,
                    txpr,
                    txal,
                )
                .await,
                "add-tax-group",
            ),
            AdminCmd::UpdateTaxRate {
                config,
                fiscal_number,
                tx_num,
                dtpr,
                txpr,
                txal,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_update_tax_rate(
                    &config,
                    fiscal_number,
                    tx_num,
                    dtpr,
                    txpr,
                    txal,
                )
                .await,
                "update-tax-rate",
            ),
            AdminCmd::RemoveTaxGroup {
                config,
                fiscal_number,
                tx_num,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_remove_tax_group(&config, fiscal_number, tx_num).await,
                "remove-tax-group",
            ),
            AdminCmd::ListTaxGroups {
                config,
                fiscal_number,
            } => match prro::admin_w4_z0::run_list_tax_groups(&config, fiscal_number).await {
                Ok(rows) => {
                    for r in rows {
                        println!(
                            "tx_num={} letter={} dtpr={:.2} txpr={:.2} txal={} active={}",
                            r.tx_num, r.letter, r.dtpr, r.txpr, r.txal, r.is_active
                        );
                    }
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin list-tax-groups: {err}");
                    std::process::exit(err.exit_code());
                }
            },

            AdminCmd::AddPayment {
                config,
                fiscal_number,
                pay_index,
                name,
                cash,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_add_payment_method(
                    &config,
                    fiscal_number,
                    pay_index,
                    name,
                    cash,
                )
                .await,
                "add-payment",
            ),
            AdminCmd::UpdatePayment {
                config,
                fiscal_number,
                pay_index,
                name,
                cash,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_update_payment_method(
                    &config,
                    fiscal_number,
                    pay_index,
                    name,
                    cash,
                )
                .await,
                "update-payment",
            ),
            AdminCmd::RemovePayment {
                config,
                fiscal_number,
                pay_index,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_remove_payment_method(&config, fiscal_number, pay_index)
                    .await,
                "remove-payment",
            ),
            AdminCmd::ListPayments {
                config,
                fiscal_number,
            } => match prro::admin_w4_z0::run_list_payment_methods(&config, fiscal_number).await {
                Ok(rows) => {
                    for r in rows {
                        println!(
                            "pay_index={} name={} iscash={} active={}",
                            r.pay_index, r.name, r.iscash, r.is_active
                        );
                    }
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin list-payments: {err}");
                    std::process::exit(err.exit_code());
                }
            },

            AdminCmd::SetFlag {
                config,
                fiscal_number,
                name,
                value,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_flag(&config, fiscal_number, name, value).await,
                "set-flag",
            ),
            AdminCmd::SetNationalReceipt {
                config,
                fiscal_number,
                enabled,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_national_receipt(&config, fiscal_number, enabled).await,
                "set-national-receipt",
            ),
            AdminCmd::ListFlags {
                config,
                fiscal_number,
            } => match prro::admin_w4_z0::run_list_flags(&config, fiscal_number).await {
                Ok(rows) => {
                    for r in rows {
                        println!("flag={} value={}", r.flag_name, r.flag_value);
                    }
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin list-flags: {err}");
                    std::process::exit(err.exit_code());
                }
            },

            AdminCmd::AddDriverMapping {
                config,
                driver_id,
                driver_number,
                canonical,
                letter,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_add_driver_mapping(
                    &config,
                    driver_id,
                    driver_number,
                    canonical,
                    letter,
                )
                .await,
                "add-driver-mapping",
            ),
            AdminCmd::UpdateDriverMapping {
                config,
                driver_id,
                driver_number,
                canonical,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_update_driver_mapping(
                    &config,
                    driver_id,
                    driver_number,
                    canonical,
                )
                .await,
                "update-driver-mapping",
            ),
            AdminCmd::RemoveDriverMapping {
                config,
                driver_id,
                driver_number,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_remove_driver_mapping(&config, driver_id, driver_number)
                    .await,
                "remove-driver-mapping",
            ),
            AdminCmd::ListDriverMappings { config, driver_id } => {
                match prro::admin_w4_z0::run_list_driver_mappings(&config, driver_id).await {
                    Ok(rows) => {
                        for r in rows {
                            println!(
                                "driver_number={} canonical_tx_num={} letter={} active={}",
                                r.driver_number,
                                r.canonical_tx_num,
                                r.driver_letter.as_deref().unwrap_or("-"),
                                r.is_active
                            );
                        }
                        Ok(())
                    }
                    Err(err) => {
                        eprintln!("prro admin list-driver-mappings: {err}");
                        std::process::exit(err.exit_code());
                    }
                }
            }

            AdminCmd::SetOutgressProfile {
                config,
                fiscal_number,
                profile,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_outgress_profile(&config, fiscal_number, profile).await,
                "set-outgress-profile",
            ),
            AdminCmd::ShowOutgressProfile {
                config,
                fiscal_number,
            } => match prro::admin_w4_z0::run_show_outgress_profile(&config, fiscal_number).await {
                Ok(profile) => {
                    println!("profile={}", profile.as_db_str());
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin show-outgress-profile: {err}");
                    std::process::exit(err.exit_code());
                }
            },

            AdminCmd::AddFn {
                config,
                fiscal_number,
                tax_number,
                fiscal_mode,
                vat_payer_inn,
                org_name,
                point_name,
                org_address,
                no_offline,
                national_check,
                tsp,
                min_offline_codes,
                max_offline_codes,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_add_fn(
                    &config,
                    prro::admin_w4_z0::AddFnArgs {
                        fiscal_number,
                        tax_number,
                        fiscal_mode,
                        vat_payer_inn,
                        org_name,
                        point_name,
                        org_address,
                        no_offline,
                        national_check,
                        tsp,
                        min_offline_codes,
                        max_offline_codes,
                    },
                )
                .await,
                "add-fn",
            ),
            AdminCmd::SetOffline {
                config,
                fiscal_number,
                offline_enabled,
                min_offline_codes,
                max_offline_codes,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_offline_settings(
                    &config,
                    fiscal_number,
                    prro::admin_w4_z0::OfflineSettings {
                        offline_enabled,
                        min_offline_codes,
                        max_offline_codes,
                    },
                )
                .await,
                "set-offline",
            ),
            AdminCmd::BootstrapDefaults {
                config,
                fiscal_number,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_bootstrap_defaults(&config, fiscal_number).await,
                "bootstrap-defaults",
            ),
        },
    }
}

/// Common mutate-command CLI dispatch: prints "OK" on success or
/// formats the typed CfgAdminError + exits with `exit_code()`.
fn w4z0_dispatch(
    result: Result<(), prro::admin_w4_z0::CfgAdminError>,
    cmd_name: &str,
) -> anyhow::Result<()> {
    match result {
        Ok(()) => {
            println!("{cmd_name}: OK");
            Ok(())
        }
        Err(err) => {
            eprintln!("prro admin {cmd_name}: {err}");
            std::process::exit(err.exit_code());
        }
    }
}
