use clap::{Parser, Subcommand};
use prro::operator_actions::ActionRequest;
use prro::{config::AppConfig, App};
use std::path::PathBuf;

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
    /// Self-update's pre-flight, run by the OLD program on the NEW one before the swap:
    /// starts the core against COPIES of the databases (config, migrations, integrity), prints
    /// one verdict line, exits 0 / non-zero. FROZEN CONTRACT (`prro::update::preflight`).
    UpdatePreflight {
        #[arg(long)]
        config: PathBuf,
        /// The copy of the main database (migrated by the pre-flight).
        #[arg(long)]
        db: PathBuf,
        /// The copy of the secure database (migrated by the pre-flight).
        #[arg(long)]
        secure_db: PathBuf,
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
    /// Self-update's helper: wait until the service has stopped, then start it (the service
    /// manager does not start again a service that stopped by itself). Started by the service
    /// after an update was put in place or rolled back.
    #[command(hide = true)]
    StartAgain {
        #[arg(long, default_value = prro::runtime::service::DEFAULT_SERVICE_NAME)]
        name: String,
    },
}

#[derive(Subcommand, Debug)]
enum UpdateCmd {
    /// The running version, the staged one, the state of the last update, the last result.
    Status {
        #[arg(long)]
        config: PathBuf,
    },
    /// Ask the update source now; a newer signed release is downloaded and staged.
    Check {
        #[arg(long)]
        config: PathBuf,
    },
    /// Install the staged release now, if the rules allow.
    Install {
        #[arg(long)]
        config: PathBuf,
    },
}

/// The commands that change the ledger — `reset-stop-mode`, `recheck-tip`, `check-held`,
/// `resolve-operator-pending`, `go-offline`, `go-online`, `request-offline-codes` — work with
/// the service running: the request goes to the service's control channel (`[control]`) and the
/// SERVICE runs it, under the register's lock; with the service stopped the command runs by
/// itself. With the service running but its channel unreachable they refuse (exit 69) and change
/// nothing (`prro::operator_actions`).
#[derive(Subcommand, Debug)]
enum AdminCmd {
    /// Self-update (`docs/operations/self-update.md`): `status`, `check` (ask the update
    /// source now), `install` (now, if the rules allow — never over a document in flight; a
    /// normal update never over an open shift). Answered by the RUNNING service; with the
    /// service stopped only `status` answers.
    Update {
        #[command(subcommand)]
        cmd: UpdateCmd,
    },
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
    /// request for offline codes). Runs while the service runs (the service does it). Uses the register's own key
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
    /// Runs while the service runs (the service does it). Exit 0 when resolved or nothing is held; 65 when kept.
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
    /// While `prro serve` runs, the SERVICE asks, with the register's own key and address (no
    /// `--host`). With it stopped: boots the App (singleton lock),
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
        /// DPS endpoint URL — with the service STOPPED only (default
        /// `https://cabinet.tax.gov.ua:9443`). While the service runs it asks with the
        /// register's own key and address, and `--host` is refused.
        #[arg(long)]
        host: Option<String>,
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
    /// A register's scheduled Z: close its shift every day at a Kyiv time (`--at 22:00`), or
    /// no longer (`--off`). The Z after 24 hours stays either way. Runs beside a serving
    /// gateway, whose automatic Z reads it at its next tick (also on the register's settings
    /// page of the admin UI).
    SetScheduledZ {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// The time of day, `HH:MM`, Kyiv.
        #[arg(long, conflicts_with = "off", required_unless_present = "off")]
        at: Option<String>,
        /// Turn the scheduled Z off.
        #[arg(long, default_value_t = false)]
        off: bool,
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

/// Listen for a graceful-shutdown signal from NOW ON; the returned future resolves on it.
///
/// On Unix, SIGINT or SIGTERM (systemd / docker stop default). The handlers are installed by
/// THIS CALL, not by the future's first poll: the supervisor first polls its stop future only
/// once the whole start is done, every listener already serving, and a SIGTERM that arrived
/// before a handler existed killed the process outright — no graceful stop (invariant #9;
/// `tests/serve_stop_during_start.rs`). A signal that arrives before the first poll is kept
/// and resolves the future at once.
/// On Windows, only Ctrl-C is supported via tokio::signal — SIGTERM has no
/// equivalent there, so the future reduces to ctrl_c().
fn shutdown_signal() -> impl std::future::Future<Output = ()> + Send {
    #[cfg(unix)]
    let installed = {
        use tokio::signal::unix::{signal, SignalKind};
        signal(SignalKind::interrupt())
            .and_then(|interrupt| Ok((interrupt, signal(SignalKind::terminate())?)))
    };
    async move {
        #[cfg(unix)]
        let received: std::io::Result<&'static str> = match installed {
            Ok((mut interrupt, mut terminate)) => tokio::select! {
                _ = interrupt.recv() => Ok("SIGINT"),
                _ = terminate.recv() => Ok("SIGTERM"),
            },
            Err(e) => Err(e),
        };
        #[cfg(not(unix))]
        let received = tokio::signal::ctrl_c().await.map(|()| "Ctrl-C");
        match received {
            Ok(sig) => tracing::info!(signal = sig, "shutting down"),
            Err(e) => tracing::error!(error = %e, "signal wait failed; shutting down"),
        }
    }
}

/// A ledger-changing admin command: through the running service's control channel, or by
/// itself with the service stopped (`prro::operator_actions::run_command`). Prints what the
/// command prints and exits with its code.
async fn ledger_action(
    config: &std::path::Path,
    request: ActionRequest,
    codes_host: Option<&str>,
) -> anyhow::Result<()> {
    let report = prro::operator_actions::run_command(config, request, codes_host).await;
    report.print();
    match report.exit_code {
        0 => Ok(()),
        code => std::process::exit(code),
    }
}

/// What the caller of [`serve_gateway`] does when it returns.
enum AfterServe {
    /// Stopped as asked.
    Stopped,
    /// Another program is now in place (an update was swapped in, or rolled back at start):
    /// hand over to it (`prro::update::restart`).
    HandOver {
        mode: prro::update::restart::RestartMode,
        program: PathBuf,
    },
}

/// A serving failure: the exit code and what to tell the operator.
type ServeFailure = (i32, String);

/// Resolves once the watch says "stop".
async fn stop_seen(rx: &mut tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Roll a new program back after a start that did not confirm.
async fn roll_back_failed_start(
    layout: &prro::update::apply::Layout,
    why: &str,
) -> Result<(), ServeFailure> {
    let state = prro::update::state::load(&layout.state_file())
        .map_err(|e| (70, format!("update state file: {e}")))?
        .ok_or_else(|| {
            (
                70,
                "update state file vanished during the start".to_string(),
            )
        })?;
    prro::update::apply::rollback(layout, state, why)
        .await
        .map_err(|e| (70, format!("ROLLBACK FAILED: {e}")))
}

/// Serve until `stop` resolves — what `prro serve` does in a console and what the Windows
/// service does under the service manager — with the self-update around it:
///
/// * before anything binds or migrates, the update's start-up side (`update::apply::
///   on_start`): repair an interrupted swap, count a new program's attempt, or roll back;
/// * a new program confirms inside the supervisor, before the boot reconciliation and the
///   first request; a start that ends before that rolls it back;
/// * an install asked for by the update loop or the operator stops the service through its
///   ordinary graceful stop (invariant #9), then installs (`update::apply::install`); if
///   nothing was swapped the service starts again on this program.
async fn serve_gateway<S>(
    config_path: &std::path::Path,
    stop: S,
) -> Result<AfterServe, ServeFailure>
where
    S: std::future::Future<Output = ()> + Send + 'static,
{
    use prro::update::apply::{self, InstallOptions, InstallOutcome, Layout, StartAction};
    use prro::update::controller::UpdateController;
    use prro::update::Trust;

    let cfg = (|| -> Result<AppConfig, prro::BootError> {
        let text = std::fs::read_to_string(config_path)?;
        AppConfig::from_toml(&text).map_err(|e| prro::BootError::ConfigParse(e.to_string()))
    })()
    .map_err(|e| (e.exit_code(), e.to_string()))?;
    let layout = Layout::for_running_program(&cfg)
        .map_err(|e| (70, format!("the program's own path: {e}")))?;
    let hand_over = AfterServe::HandOver {
        mode: cfg.updates.restart,
        program: layout.exe.clone(),
    };
    // Self-update (f)(g): BEFORE anything binds or any migration runs.
    let start = apply::on_start(&layout).await.map_err(|e| (70, e))?;
    if start == StartAction::RolledBack {
        return Ok(hand_over);
    }
    let mut confirm_pending = start == StartAction::ConfirmAfterBoot;

    // The stop, seen by every serving round (an install that changed nothing serves again).
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop.await;
        let _ = stop_tx.send(true);
    });

    loop {
        let app = match App::boot(cfg.clone()).await {
            Ok(app) => app,
            Err(e) if confirm_pending => {
                roll_back_failed_start(&layout, &format!("the new program did not start: {e}"))
                    .await?;
                return Ok(hand_over);
            }
            Err(e) => return Err((e.exit_code(), format!("boot failed: {e}"))),
        };
        let controller = UpdateController::new(
            cfg.updates.clone(),
            layout.clone(),
            Trust::production(),
            config_path.to_path_buf(),
        );
        controller.set_confirm_pending(confirm_pending);
        app.attach_updates(controller.clone());
        let result = if app.config().supervisor.enabled {
            // RS-1 M3 — runtime supervisor (composition root + boot
            // recovery + drain/probe loops).  Gated by config; default
            // off → the M1-idle branch below, byte-identical to before.
            tracing::info!(
                version = env!("CARGO_PKG_VERSION"),
                "prro starting (M3 — supervisor enabled)"
            );
            let mut rx = stop_rx.clone();
            let asked = controller.clone();
            let shutdown = async move {
                tokio::select! {
                    () = stop_seen(&mut rx) => {}
                    () = asked.install_requested() => {}
                }
            };
            prro::runtime::supervisor::run(app, shutdown).await
        } else {
            tracing::info!(
                version = env!("CARGO_PKG_VERSION"),
                "prro listening (M1 — idle; supervisor disabled)"
            );
            // Nothing is served: a pending update is confirmed at once.
            let confirmed = controller.confirm_if_pending(app.db()).await;
            if confirmed.is_ok() {
                stop_seen(&mut stop_rx.clone()).await;
            }
            drop(app);
            confirmed
        };
        // A new program that stopped before it confirmed is rolled back.
        if confirm_pending && apply::awaiting_confirmation(&layout) {
            let why = match &result {
                Err(e) => format!("the new program stopped before it confirmed: {e:#}"),
                Ok(()) => "the new program stopped before it confirmed".to_string(),
            };
            roll_back_failed_start(&layout, &why).await?;
            return Ok(hand_over);
        }
        confirm_pending = false;
        result.map_err(|e| (1, format!("{e:#}")))?;
        if *stop_rx.borrow() {
            return Ok(AfterServe::Stopped);
        }
        let Some(staged) = controller.take_install_request() else {
            return Ok(AfterServe::Stopped);
        };
        let options = InstallOptions {
            config_path: config_path.to_path_buf(),
            preflight_timeout: std::time::Duration::from_secs(cfg.updates.preflight_timeout_secs),
            from_version: Trust::production().running(),
            interrupt_after: None,
        };
        match apply::install(&layout, &staged, &options).await {
            InstallOutcome::Swapped => return Ok(hand_over),
            InstallOutcome::NotInstalled(reason) => {
                tracing::warn!(%reason, "the update was not installed; serving again on this program");
            }
            InstallOutcome::Interrupted(step) => {
                return Err((70, format!("install interrupted after {step:?}")));
            }
        }
        if *stop_rx.borrow() {
            return Ok(AfterServe::Stopped);
        }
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
            ServiceCmd::StartAgain { name } => {
                service::windows::start_again(&name, std::time::Duration::from_secs(300))?;
                Ok(format!("SERVICE_STARTED_AGAIN OK name={name}"))
            }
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
            match serve_gateway(&config, stop.wait()).await {
                Ok(AfterServe::Stopped) => 0,
                // The service manager does not start again a service that stopped by itself:
                // a detached helper of the program now in place starts it once it has stopped.
                Ok(AfterServe::HandOver { program, .. }) => {
                    match prro::update::restart::start_service_again_later(&program, &service_name)
                    {
                        Ok(()) => tracing::info!("another program is in place; the service starts again"),
                        Err(error) => tracing::error!(%error, "could not start the helper that starts the service again"),
                    }
                    0
                }
                Err((code, message)) => {
                    tracing::error!(error = %message, "the gateway stopped with an error");
                    u32::try_from(code).unwrap_or(1).max(1)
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
            // Listening before anything binds: a stop that arrives while the service is still
            // starting is a graceful stop, not the system's default for SIGTERM.
            match serve_gateway(&config, shutdown_signal()).await {
                Ok(AfterServe::Stopped) => Ok(()),
                Ok(AfterServe::HandOver { mode, program }) => {
                    prro::update::restart::hand_over_and_exit(mode, &program)
                }
                Err((code, message)) => {
                    eprintln!("prro: {message}");
                    std::process::exit(code);
                }
            }
        }
        Cmd::UpdatePreflight {
            config,
            db,
            secure_db,
        } => {
            let verdict = prro::update::preflight::run(&config, &db, &secure_db).await;
            println!("{}", verdict.line());
            if verdict.ok {
                Ok(())
            } else {
                std::process::exit(1)
            }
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
            AdminCmd::Update { cmd } => {
                use prro::update::controller::UpdateRequest;
                let (config, request) = match cmd {
                    UpdateCmd::Status { config } => (config, UpdateRequest::Status),
                    UpdateCmd::Check { config } => (config, UpdateRequest::Check),
                    UpdateCmd::Install { config } => (config, UpdateRequest::Install),
                };
                let report = prro::update::controller::run_command(&config, request).await;
                report.print();
                match report.exit_code {
                    0 => Ok(()),
                    code => std::process::exit(code),
                }
            }
            AdminCmd::ResetStopMode {
                config,
                fiscal_number,
                reason,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::ResetStopMode {
                        fiscal_number,
                        reason,
                    },
                    None,
                )
                .await
            }
            AdminCmd::RecheckTip {
                config,
                fiscal_number,
            } => ledger_action(&config, ActionRequest::RecheckTip { fiscal_number }, None).await,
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
            } => ledger_action(&config, ActionRequest::CheckHeld { fiscal_number }, None).await,
            AdminCmd::ResolveOperatorPending {
                config,
                fiscal_number,
                reservation_id,
                resolution,
                accepted_fiscal_number,
                mac_seed,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::ResolveOperatorPending {
                        fiscal_number,
                        reservation_id,
                        resolution,
                        accepted_fiscal_number,
                        mac_seed,
                    },
                    None,
                )
                .await
            }
            AdminCmd::GoOffline {
                config,
                fiscal_number,
                reason,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::GoOffline {
                        fiscal_number,
                        reason,
                    },
                    None,
                )
                .await
            }
            AdminCmd::GoOnline {
                config,
                fiscal_number,
                reason,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::GoOnline {
                        fiscal_number,
                        reason,
                    },
                    None,
                )
                .await
            }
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
            } => {
                ledger_action(
                    &config,
                    ActionRequest::RequestOfflineCodes {
                        fiscal_number,
                        size,
                        di,
                    },
                    host.as_deref(),
                )
                .await
            }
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
            AdminCmd::SetScheduledZ {
                config,
                fiscal_number,
                at,
                off,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_scheduled_z(
                    &config,
                    fiscal_number,
                    match (at, off) {
                        (Some(at), false) => prro::admin_w4_z0::ScheduledZChange::At(at),
                        _ => prro::admin_w4_z0::ScheduledZChange::Off,
                    },
                )
                .await,
                "set-scheduled-z",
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
