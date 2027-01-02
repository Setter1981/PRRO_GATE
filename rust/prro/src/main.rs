use clap::{Parser, Subcommand};
use prro::admin_tls::TlsCommand;
use prro::admin_w4_z0::CallerCommand;
use prro::operator_actions::ActionRequest;
use prro::{config::AppConfig, App};
use std::path::PathBuf;

#[derive(Parser, Debug)]
// `--version`: the exact build and the target it was built for (`telemetry::VERSION_LINE`).
#[command(name = "prro", version = prro::telemetry::VERSION_LINE, about = "PRRO Gateway")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Print the exact build and the target it was built for, and exit:
    /// `prro 0.2.5+16706dfe (x86_64-pc-windows-msvc)`.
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
    /// Ask the update source now; a newer signed release is downloaded and staged. A release
    /// whose package failed its pre-flight or was rolled back is not taken again.
    Check {
        #[arg(long)]
        config: PathBuf,
        /// Take once more — for one attempt — a release whose package failed its pre-flight or
        /// was rolled back (without it such a release is not tried again).
        #[arg(long)]
        retry_failed: bool,
    },
    /// Install the staged release now, if the rules allow.
    Install {
        #[arg(long)]
        config: PathBuf,
    },
    /// Whether the gateway installs a staged release BY ITSELF: `on` (the default) — when the
    /// rules allow; `off` — only on the operator's request (`install`, the admin page's
    /// button), by the same rules. Checking, downloading and staging go on either way.
    /// Answered by the running service; with the service stopped, set in its database.
    Auto {
        /// `on` or `off`.
        #[arg(value_parser = ["on", "off"])]
        switch: String,
        #[arg(long)]
        config: PathBuf,
    },
    /// Take the releases from another channel: the address in `[updates] manifest_url` with its
    /// `/channels/<name>/` replaced. The channel's manifest is fetched and verified first —
    /// publish, then switch; refused, nothing changes. A release staged from the old channel is
    /// forgotten; the switch never downgrades and overrides neither `enabled` nor `auto off`. It
    /// stays until the next switch, or until `manifest_url` itself is changed. Answered by the
    /// running service.
    Channel {
        /// The channel: 1 to 32 of a-z, 0-9 and `-`.
        name: String,
        #[arg(long)]
        config: PathBuf,
    },
    /// The operator's way out of a REFUSED rollback (docs/operations/self-update.md):
    /// `--retry` tries the program in place again (also after its attempts are used up),
    /// `--confirm` declares it good. Audited CRITICAL. Only with the service stopped.
    Resolve {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, conflicts_with = "confirm", required_unless_present = "confirm")]
        retry: bool,
        #[arg(long)]
        confirm: bool,
    },
}

/// The commands that change the ledger — `reset-stop-mode`, `recheck-tip`, `recheck-document`, `check-held`,
/// `resolve-operator-pending`, `go-offline`, `go-online`, `request-offline-codes`,
/// `adopt-register`, `check-registration`, `deregister` (and the read-only `check-before-deregistration`) — work with
/// the service running: the request goes to the service's control channel (`[control]`) and the
/// SERVICE runs it, under the register's lock; with the service stopped the command runs by
/// itself. With the service running but its channel unreachable they refuse (exit 69) and change
/// nothing (`prro::operator_actions`).
#[derive(Subcommand, Debug)]
enum AdminCmd {
    /// Self-update (`docs/operations/self-update.md`): `status`, `check` (ask the update
    /// source now), `install` (now, if the rules allow — never over a document in flight; a
    /// normal update never over an open shift), `auto on|off` (whether the gateway installs by
    /// itself), `channel <name>` (where the releases come from). Answered by the RUNNING service;
    /// with the service stopped only `status` and `auto` answer.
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

    /// Ask the tax service once more about a document it did not confirm (in manual reconciliation
    /// after "no such document" or another document's number; the maintenance page: "Перевірити в
    /// ДПС ще раз"). The document goes back to SENT and the gateway's own check runs again: nothing
    /// is sent. Answers CONFIRMED or NOT_YET (exit 0 — the gateway asks again by itself), or
    /// NOT_CONFIRMED (exit 65 — it stays in manual reconciliation). Refused (nothing changed) for any
    /// other document, on a stopped register, over a shift in manual reconciliation, and for an
    /// online document while the register is not ONLINE. Runs while the service runs (the service
    /// does it).
    RecheckDocument {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
        /// The document's id — 32 hex characters (16 bytes), from the journal (`document_id`).
        #[arg(long = "document")]
        document_id: String,
    },

    /// Take over a register that already has documents on the tax service (it worked under
    /// another program, or this gateway's database was lost) and never issued a document here
    /// (one that did: --resume-after-other-program):
    /// asks the tax service for the register's state and its latest document — nothing is sent
    /// — and continues the chain of signatures from that document, so the first shift open is
    /// accepted. Refused while the tax service reports a shift open (close it with a Z report in
    /// the program that opened it) or an unfinished offline session. Runs while the service runs
    /// (the service does it), with the register's own key and tax-service address, or with the
    /// service stopped — also on a database the service has not started with yet (after
    /// `migrate`, `add-fn`, `add-operator`): the adoption creates the register's initial state.
    AdoptRegister {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
        /// The number the register's next Z report must carry at least (from the last Z report
        /// the other program printed). Optional: when the tax service's latest document is a Z
        /// report, its number + 1 is taken anyway. The Z counter is only ever raised.
        #[arg(long)]
        next_z_number: Option<String>,
        /// Check without writing: every check the adoption makes — the register here, the tax
        /// service's status, each step of reading its latest document (envelope, content,
        /// fields, register and taxpayer), what the seed and the Z counter would become — one
        /// line each, then the verdict. Writes nothing at all; exits as the real run would.
        #[arg(long)]
        dry_run: bool,
        /// Consent for a register that already issued documents HERE (the shop worked in
        /// another program while the gateway stood, or this database was restored from an older
        /// copy; the start blocks it — TIP_GUARD_STALE_LEDGER): continue its chain from the tax
        /// service's latest document anyway. Only when everything here is settled (shift
        /// closed, nothing in flight or held, no undelivered offline document); the history here
        /// is kept, the Z counter only raised, the block lifted. Without it such a register is
        /// refused. Try it with --dry-run first.
        #[arg(long)]
        resume_after_other_program: bool,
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

    /// Before the register is taken off the tax service's books (Order 317, section III point 2:
    /// every offline copy, every Z report and the offline notices delivered first) — READ-ONLY.
    /// Checks here: the register and its cashier key, the mode ONLINE, the shift closed, nothing
    /// in flight or awaiting a ruling, no undelivered offline document or notice, nothing in
    /// manual reconciliation, every Z report delivered; asks the tax service (statusRro,
    /// lastChk): no shift open and not offline there, its latest document ours and a Z report.
    /// One line each, then the verdict. Writes nothing (no audit row), sends no document; the
    /// gateway has no action that removes a register. Runs while the service runs (the service
    /// does it) or with it stopped. Exit 0 — can be deregistered; 65 — not yet; 75 / 77 — the
    /// tax service could not be asked.
    CheckBeforeDeregistration {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// Ask the tax service now whether it still holds the register (the maintenance page:
    /// "Перевірити реєстрацію каси"). The service asks by itself at its start and every
    /// `[registration] check_every_secs`; this puts the same question out of turn. Exit 0 —
    /// registered (a register working offline because of the opposite answer returns online by
    /// itself); 65 — not registered (REGISTRATION_NOT_CONFIRMED): nothing is sent until the tax
    /// service says it is, meanwhile the register may work offline (go-offline); this never ends a
    /// register — see `deregister`; 75 — no answer that says.
    /// Runs while the service runs (the service does it) or with it stopped.
    CheckRegistration {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// The tax service no longer holds the register: finish it here FOR GOOD (DEREGISTERED — it
    /// never issues a document again; nothing undelivered is delivered). The gateway never does
    /// this by itself: the tax service's faults have answered "not registered" to registers that
    /// were. Done only when its last word is "not registered", it first said so an hour ago or
    /// more, and it says so again now (this command asks). Exit 65 — refused:
    /// DEREGISTRATION_NOT_SUSPECTED, DEREGISTRATION_TOO_EARLY (with the seconds left),
    /// REGISTER_IS_REGISTERED; 75 — DEREGISTRATION_CHECK_UNAVAILABLE, ask later; 64 — without
    /// --i-am-sure. The maintenance page: "Зняти касу з обліку назавжди". Runs while the service
    /// runs (the service does it) or with it stopped.
    Deregister {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        fiscal_number: String,
        /// This cannot be undone.
        #[arg(long)]
        i_am_sure: bool,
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
        /// One of: `accepted` | `not-accepted` | `not-accepted-offline` (the offline documents
        /// behind it are cancelled) | `not-accepted-offline-deliver-rest` (they are delivered) |
        /// `mac-reseed`.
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

    /// Resume delivery after the operator's ruling on the held document of an offline drain's
    /// stop (`accepted` or `not-accepted-offline`): the register's shifts return to their states before the stop (derived from
    /// the ledger, cross-checked with the stop's journal row), in one transaction, and the next
    /// drain tick carries on. Nothing else changes; no call to the tax service. The
    /// ruling does it by itself — this command is for when that step was refused or failed. Runs
    /// while the service runs (the service does it) or with it stopped. Exit 0 — resumed; 64 —
    /// refused (`DELIVERY_RESUME_*`, nothing changed but the refusal's journal row).
    ResumeDelivery {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// «Передати ще раз» — send a held document once more: an offline document the drain holds (the
    /// tax service refused it for a cause that is removed now, or its answer was lost and the tax
    /// service did not get it), or an ONLINE sale, return, service cash, cash advance, shift open
    /// or Z report held after a lost answer (the service's own three attempts spent). Not an online
    /// `SHIFT_CLOSE` nor the offline session's END: those have their ruling
    /// (`resolve-operator-pending`). The tax service is asked first where its chain
    /// ends: our document already there — accepted with its id, nothing sent; its predecessor (for
    /// the register's first document: no check at all) — the SAME stored bytes are sent again and,
    /// accepted, delivery resumes (an online document: the register sells again); anything else —
    /// refused, nothing sent. A refusal changes nothing. Runs while the service runs (the service does it) or with it stopped. Exit 0 —
    /// accepted; 64 — not a document this sends again (`DELIVERY_RETRY_*`); 65 — the tax service's
    /// answer does not allow it (refused again, or its chain ends elsewhere); 75 — try again later.
    RetryDelivery {
        #[arg(long)]
        config: PathBuf,
        /// The register's fiscal number.
        #[arg(long = "fn")]
        fiscal_number: String,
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
        /// How long the register stays offline though the tax service answers: 90s, 30m, 2h.
        /// Then the service asks the tax service again and goes online by itself; earlier — when
        /// an offline limit or the offline codes run out, or by go-online. For a register held
        /// offline already it replaces the term.
        #[arg(long = "for", default_value = "2h", value_name = "TERM", value_parser = prro::services::offline_sync::offline_hold::parse_term)]
        for_s: u32,
    },

    /// A′.3 PR-O1 — operator GO_ONLINE.  Flips node mode
    /// OFFLINE|GOING_OFFLINE→GOING_ONLINE; drain convergence to ONLINE follows
    /// via the supervisor (O2).  Gated like GO_OFFLINE.  Ends the term of a go-offline.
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
        /// Number of codes to request (default: as many as the gateway asks for by itself — the
        /// register's own number, or `[offline] auto_replenish_batch` when it has none).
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
        /// Make every check the registration makes (register, key file, password, validity,
        /// whose key, on the register already) and write nothing; the CA is not asked.
        #[arg(long)]
        dry_run: bool,
        /// A cashier already on the register WITH THIS KEY is left as is and that is a
        /// success (a re-run changes nothing); with another key he is left as is, refused.
        #[arg(long)]
        if_absent: bool,
        /// Refuse unless --fn is a TEST register.
        #[arg(long)]
        test_register_only: bool,
        /// For a calling program: the first line printed on stdout is
        /// `ADD_OPERATOR_OUTCOME <TOKEN> [field=value ...]` and the exit code is the outcome's
        /// own: 0 REGISTERED / WOULD_REGISTER / ALREADY_SAME_KEY; 64 INVALID_INPUT; 70 FAILED;
        /// 80 ALREADY_REGISTERED; 81 ALREADY_OTHER_KEY; 82 KEY_FILE_MISSING; 83
        /// KEY_DOES_NOT_OPEN; 84 CERTIFICATE_EXPIRED; 85 KEY_OF_ANOTHER_PERSON; 86
        /// NO_CERTIFICATE; 87 REGISTER_UNKNOWN; 88 REGISTER_NOT_TEST. Never a password, a
        /// path, a name or a full tax number in that line.
        #[arg(long)]
        outcome_codes: bool,
    },

    /// Give a cashier his RENEWED key (a new certificate of the same person): it is opened
    /// with the service's loader, must be valid now and issued to the same person (the tax
    /// number in the certificate), and is stored as his next key. It becomes his key at the
    /// first moment he has no open shift of his own on the register — at once when he has
    /// none; otherwise after that shift is closed, at the latest at his next shift open. The
    /// old key is kept as history. The owner must register the new key at the tax service
    /// (form 5-ПРРО) before the cashier's first shift with it. May run beside the service.
    /// Password as for add-operator.
    RenewOperatorKey {
        #[arg(long)]
        config: PathBuf,
        /// The cashier (the INN he was registered with).
        #[arg(long)]
        inn: String,
        /// The renewed key file.
        #[arg(long)]
        key_path: String,
        /// The register he works on.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

    /// Make an active cashier the register's PRIMARY (whose key signs what no cashier is
    /// named for: recovery, the drain, the probes, the automatic Z, the offline-code request).
    /// At once when the register has no open shift; otherwise staged and applied when that
    /// shift is closed (documents of an open shift keep their signer). Beside the running
    /// service the change is staged and the service applies it within seconds. `--cancel`
    /// cancels a staged change.
    SetPrimaryOperator {
        #[arg(long)]
        config: PathBuf,
        /// The cashier (the INN he was registered with); not needed with --cancel.
        #[arg(long, required_unless_present = "cancel")]
        inn: Option<String>,
        /// The register.
        #[arg(long = "fn")]
        fiscal_number: String,
        /// Cancel the staged change instead.
        #[arg(long)]
        cancel: bool,
    },

    /// Remove a cashier from a register (the row is kept as history, his key unloaded by the
    /// service within seconds). Refused while he has a shift open that he opened there, and
    /// for the register's last cashier. Removing the primary makes the earliest-added
    /// remaining cashier the primary. May run beside the service.
    RemoveOperator {
        #[arg(long)]
        config: PathBuf,
        /// The cashier (the INN he was registered with).
        #[arg(long)]
        inn: String,
        /// The register.
        #[arg(long = "fn")]
        fiscal_number: String,
    },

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
    /// Point an operator at the place its key file now lives — for a key that MOVED (another
    /// folder or drive, a database carried to another computer). The file must open with the
    /// password already stored for the operator and, if the old file is still readable, be
    /// the same key. Does not replace the key, the cashier or the password. Stop the service
    /// first.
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
        /// The business's name, printed on every receipt. Required, like the point's name and
        /// the address: without one of them the register is refused (HEADER_FIELD_EMPTY).
        /// `set-header` changes them later.
        #[arg(long)]
        org_name: Option<String>,
        /// The point's name. Required.
        #[arg(long)]
        point_name: Option<String>,
        /// The point's address. Required.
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
        /// The port the cash-register program will reach the register on (this computer only).
        /// Omit it: the next free port is taken and printed. A register the config file has a
        /// [[listeners]] entry for keeps that one.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Make a register's listener, or move it to another port: the address the cash-register
    /// program is given is printed. Not for a register served by a [[listeners]] entry of the
    /// config file. Runs beside a serving gateway, which serves the new port within seconds and
    /// only then closes the old one (also on the register's settings page of the admin UI).
    SetListener {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// 1024 to 65535; omit it to take the next free one.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Have a register's listener answer calling programs on other computers (`on`), or on this
    /// computer only (`off`, the default). On the network EVERY request needs a caller's key
    /// (`caller-key add`), from this computer too: give the programs their keys first. The channel
    /// is plain HTTP. Runs beside a serving gateway, which moves the listener within seconds.
    SetNetwork {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        /// `on` or `off`.
        state: String,
    },
    /// Ask every caller of a register for a key also while its listener answers on this computer
    /// only: for a layer in front of the gateway, which makes every caller look local. `off` is
    /// refused while the network is on. In force from the next request. Runs beside a serving
    /// gateway.
    SetCallerKeyRequired {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        /// `on` or `off`.
        state: String,
    },
    /// The keys of a register's calling programs: one per program, at most 8 live.
    CallerKey {
        #[command(subcommand)]
        cmd: CallerKeyCmd,
    },
    /// The web pages that may call a register: exactly the origins given (`https://shop.example`,
    /// `http://192.0.2.7:8080`), none given — no page may. In force from the next request. Runs
    /// beside a serving gateway.
    SetOrigins {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        origins: Vec<String>,
    },
    /// HTTPS on a register's listener (off by default): turn it on or off, see, make, install and
    /// export its certificate. The callers' keys stay as they are. Each command runs beside a serving
    /// gateway.
    Tls {
        #[command(subcommand)]
        cmd: TlsCmd,
    },
    /// Change a register's offline settings: may it work offline, and its own minimum /
    /// batch of offline codes (0 — the gateway's `[offline]` numbers); the batch in force must be
    /// above the minimum in force. Only the values given change. Runs beside a serving gateway, which reads them at its next look.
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
    /// The problem journal — what went wrong on this gateway, by class, newest first (the
    /// same as the admin page "Журнал проблем"). `--ack <N>` marks row N "переглянуто"
    /// (nothing is deleted). Runs beside a serving gateway.
    Problems {
        #[arg(long)]
        config: PathBuf,
        /// Only this register's rows.
        #[arg(long = "fn")]
        fiscal_number: Option<String>,
        /// Mark this row "переглянуто" first.
        #[arg(long)]
        ack: Option<i64>,
    },
    /// Sending statistics and error reports to the developer: shows the state; `--level
    /// 0|1|2` sets it (0 — nothing is sent; 1 — statistics and errors; 2 — also extended
    /// diagnostics of problem documents). The same switch as on the admin page "Шлюз".
    Telemetry {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        level: Option<u8>,
    },
    /// A register's cash in the drawer across shifts: `carry` — a new shift opens with the
    /// previous shift's closing drawer; `reset` — with 0, like WebCheck (the default; the
    /// cashiers record the morning float with a service deposit). Applies from the next shift
    /// open. Runs beside a serving gateway (also on the register's settings page of the admin
    /// UI).
    SetCashCarry {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// `carry` or `reset`.
        #[arg(long)]
        mode: String,
    },
    /// How a register's cash console rounds a cash receipt, by the coins its till has: `ten` — to
    /// 10 kopecks (the default; no coins under 10 kopecks); `fifty` — to 50 kopecks (no 10-kopeck
    /// coins either); `none` — not rounded. Only the console's receipts: a cash-register program
    /// states its own rounding. Applies from the next receipt. Runs beside a serving gateway (also
    /// on the register's settings page of the admin UI).
    SetCashRounding {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// `ten`, `fifty` or `none`.
        #[arg(long)]
        mode: String,
    },
    /// Change a register's header — what its receipts and reports print on top: the business's
    /// name, the point's name and address, the tax number, the VAT number. A value not given
    /// keeps the stored one; none of the three texts may end up empty. In force from the next
    /// document; stored documents keep their header. The tax number and the VAT number change
    /// only with the shift closed and every document delivered
    /// (HEADER_CHANGE_NEEDS_CLOSED_SHIFT). Runs beside a serving gateway (also on the
    /// register's settings page of the admin UI).
    SetHeader {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// The business's name.
        #[arg(long)]
        name: Option<String>,
        /// The point's name.
        #[arg(long)]
        point_name: Option<String>,
        /// The point's address.
        #[arg(long)]
        address: Option<String>,
        /// 8 to 12 digits.
        #[arg(long)]
        tax_number: Option<String>,
        /// Exactly 12 digits; `""` clears it (not a VAT payer).
        #[arg(long)]
        vat_number: Option<String>,
    },
    /// A register's "sale of excisable goods is allowed" setting: `yes` when the register's
    /// fiscal number is entered in a licence to sell excisable goods, or when the shop sells only
    /// excisable goods that need no licence (wine without added spirit). Without it (the default)
    /// a sale with a line in an excise tax group is refused; a line in an excise group needs its
    /// УКТ ЗЕД code either way. Also "sale by whole bottles only" (`--whole-bottles`). A value
    /// not given keeps the stored one. Runs beside a serving gateway (also on the register's
    /// settings page of the admin UI).
    #[command(group(
        clap::ArgGroup::new("change")
            .required(true)
            .multiple(true)
            .args(["allowed", "whole_bottles"])
    ))]
    SetExciseSale {
        #[arg(long)]
        config: PathBuf,
        #[arg(long = "fn")]
        fiscal_number: String,
        /// `yes` or `no`.
        #[arg(long)]
        allowed: Option<String>,
        /// `yes` or `no` — sale by whole bottles only, for a shop selling by the piece: every line
        /// with excise stamps has a whole quantity and one stamp per unit. Leave `no` where goods
        /// are sold by volume (litres) or alcohol is poured by the portion.
        #[arg(long)]
        whole_bottles: Option<String>,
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

/// The keys of a register's calling programs. Each command runs beside a serving gateway.
#[derive(Subcommand, Debug)]
enum CallerKeyCmd {
    /// Make a key for one calling program. The key is printed once, here, and kept nowhere.
    Add {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        /// Which program the key is for.
        #[arg(long)]
        label: String,
    },
    /// Revoke a key by its id (`caller-key list`): its program is refused from the next request.
    Revoke {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        key_id: String,
    },
    /// Every key made, live and revoked: id, state, label — never the key.
    List {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
    },
}

/// HTTPS on a register's listener. The certificate and its key are files beside the database, in
/// `tls/`.
#[derive(Subcommand, Debug)]
enum TlsCmd {
    /// Speak HTTPS on the listener's port, and no plain HTTP any more. Without a certificate one is
    /// made, for this computer's names and addresses.
    On {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        /// One more name or address the calling programs use; may be given several times.
        #[arg(long = "name")]
        names: Vec<String>,
    },
    /// Speak plain HTTP again. The certificate stays.
    Off {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
    },
    /// The certificate: its fingerprint, names, end, and whose it is.
    Show {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
    },
    /// Install your own certificate and its private key (PEM); both are checked and copied.
    UseFiles {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        /// The certificate, its chain after it.
        #[arg(long)]
        cert: PathBuf,
        /// Its private key, without a password.
        #[arg(long)]
        key: PathBuf,
    },
    /// Make a new certificate; the calling programs then have to trust the new one. The old one is
    /// kept beside it once.
    Renew {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        /// One more name or address; none given — the names of the certificate it replaces.
        #[arg(long = "name")]
        names: Vec<String>,
    },
    /// Write the public certificate into a new file, for the calling programs to trust. Never the key.
    ExportCert {
        #[arg(long)]
        config: PathBuf,
        fiscal_number: String,
        #[arg(long)]
        out: PathBuf,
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

use prro::update::serve::AfterServe;

/// The serving process with the self-update around it (`prro::update::serve`), for the
/// program that runs: its own path and the release keys compiled into it.
async fn serve_gateway<S>(
    config_path: &std::path::Path,
    stop: S,
) -> Result<AfterServe, prro::update::serve::ServeFailure>
where
    S: std::future::Future<Output = ()> + Send + 'static,
{
    let exe = std::env::current_exe().map_err(|e| (70, format!("the program's own path: {e}")))?;
    prro::update::serve::serve_gateway(
        config_path,
        stop,
        prro::update::serve::ServeOptions::production(exe),
    )
    .await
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
        .finish()
        .with(prro::telemetry::logs::ErrorCountLayer)
        .init();
    prro::telemetry::sysinfo::mark_running_as_service();
    let config = layout.config.clone();
    // What the service manager is told a stop may take: the gateway's own grace window is
    // read from the config once it is loaded; before that, a generous fixed figure.
    let stop_wait = std::time::Duration::from_secs(120);
    let service_name = name.clone();
    service::windows::run(&name, stop_wait, move |stop| {
        tracing::info!(service = %service_name, config = %config.display(), "service starting");
        let runtime = match prro::runtime::async_runtime::build() {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!(%error, "could not start the async runtime");
                return 1;
            }
        };
        // The service manager does not start again a service that stopped by itself: a
        // hand-over starts a detached helper of the program now in place, which starts it once
        // it has stopped; an end that must come back without one ends the process without
        // reporting "stopped" — the service manager's restart actions start it again
        // (`update::restart::service_end`).
        let served = runtime.block_on(serve_gateway(&config, stop.wait()));
        use prro::update::restart::{service_end, start_service_again_later, ServiceEnd};
        match service_end(&served, |program| {
            start_service_again_later(program, &service_name)
        }) {
            ServiceEnd::Stopped(code) => {
                tracing::info!(exit_code = code, "service stopped");
                code
            }
            ServiceEnd::RestartByServiceManager => {
                tracing::warn!("ending without reporting stopped: the service manager starts the service again");
                std::process::exit(prro::update::restart::EXIT_CODE_RESTART)
            }
        }
    })
}

use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

fn main() -> anyhow::Result<()> {
    // Crash capture first (`telemetry::crash`): a panic writes its record, then does what
    // it did before (the previous hook runs; nothing about unwinding changes).
    prro::telemetry::crash::install_hook();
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
        .finish()
        // ERROR / WARN counted by call site (`telemetry::logs`): never blocks logging.
        .with(prro::telemetry::logs::ErrorCountLayer)
        .init();
    prro::runtime::async_runtime::build()?.block_on(run(cli))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.cmd {
        Cmd::Version => {
            println!("prro {}", prro::telemetry::VERSION_LINE);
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
                let report = match cmd {
                    UpdateCmd::Status { config } => {
                        prro::update::controller::run_command(&config, UpdateRequest::Status).await
                    }
                    UpdateCmd::Check {
                        config,
                        retry_failed,
                    } => {
                        let request = if retry_failed {
                            UpdateRequest::CheckRetryFailed
                        } else {
                            UpdateRequest::Check
                        };
                        prro::update::controller::run_command(&config, request).await
                    }
                    UpdateCmd::Install { config } => {
                        prro::update::controller::run_command(&config, UpdateRequest::Install).await
                    }
                    UpdateCmd::Auto { switch, config } => {
                        let request = if switch == "on" {
                            UpdateRequest::AutoOn
                        } else {
                            UpdateRequest::AutoOff
                        };
                        prro::update::controller::run_command(&config, request).await
                    }
                    UpdateCmd::Channel { name, config } => {
                        let request = UpdateRequest::Channel { name };
                        prro::update::controller::run_command(&config, request).await
                    }
                    UpdateCmd::Resolve { config, retry, .. } => {
                        use prro::update::apply::Resolution;
                        let how = if retry {
                            Resolution::Retry
                        } else {
                            Resolution::Confirm
                        };
                        prro::update::controller::run_resolve(&config, how).await
                    }
                };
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
            AdminCmd::RecheckDocument {
                config,
                fiscal_number,
                document_id,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::RecheckDocument {
                        fiscal_number,
                        document_id,
                    },
                    None,
                )
                .await
            }
            AdminCmd::AdoptRegister {
                config,
                fiscal_number,
                next_z_number,
                dry_run,
                resume_after_other_program,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::AdoptRegister {
                        fiscal_number,
                        next_z_number,
                        dry_run,
                        resume_after_other_program,
                    },
                    None,
                )
                .await
            }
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
            AdminCmd::CheckBeforeDeregistration {
                config,
                fiscal_number,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::CheckBeforeDeregistration { fiscal_number },
                    None,
                )
                .await
            }
            AdminCmd::CheckRegistration {
                config,
                fiscal_number,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::CheckRegistration { fiscal_number },
                    None,
                )
                .await
            }
            AdminCmd::Deregister {
                config,
                fiscal_number,
                i_am_sure,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::Deregister {
                        fiscal_number,
                        i_am_sure,
                    },
                    None,
                )
                .await
            }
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
            AdminCmd::ResumeDelivery {
                config,
                fiscal_number,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::ResumeDelivery { fiscal_number },
                    None,
                )
                .await
            }
            AdminCmd::RetryDelivery {
                config,
                fiscal_number,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::RetryDelivery { fiscal_number },
                    None,
                )
                .await
            }
            AdminCmd::GoOffline {
                config,
                fiscal_number,
                reason,
                for_s,
            } => {
                ledger_action(
                    &config,
                    ActionRequest::GoOffline {
                        fiscal_number,
                        reason,
                        for_s,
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
            AdminCmd::RenewOperatorKey {
                config,
                inn,
                key_path,
                fiscal_number,
            } => match prro::cashier_keys::run_renew_operator_key(
                &config,
                inn,
                key_path,
                fiscal_number,
            )
            .await
            {
                Ok(report) => {
                    let (out, notes) = prro::cashier_keys::renew_report_lines(&report);
                    println!("{out}");
                    for note in notes {
                        eprintln!("{note}");
                    }
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin renew-operator-key: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::SetPrimaryOperator {
                config,
                inn,
                fiscal_number,
                cancel,
            } => match prro::cashier_keys::run_set_primary_operator(
                &config,
                fiscal_number.clone(),
                inn,
                cancel,
            )
            .await
            {
                Ok(report) => {
                    println!(
                        "{}",
                        prro::cashier_keys::primary_report_line(&fiscal_number, &report)
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin set-primary-operator: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::RemoveOperator {
                config,
                inn,
                fiscal_number,
            } => match prro::cashier_keys::run_remove_operator(&config, inn, fiscal_number).await {
                Ok(removed) => {
                    println!(
                        "ADMIN_OPERATOR_REMOVED OK fiscal_number={} new_primary={}",
                        removed.fiscal_number,
                        removed.new_primary.as_deref().unwrap_or("-"),
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("prro admin remove-operator: {err}");
                    std::process::exit(err.exit_code());
                }
            },
            AdminCmd::AddOperator {
                config,
                inn,
                name,
                key_path,
                fiscal_number,
                dry_run,
                if_absent,
                test_register_only,
                outcome_codes,
            } if dry_run || if_absent || test_register_only || outcome_codes => {
                let options = prro::admin::AddOperatorOptions {
                    dry_run,
                    if_absent,
                    test_register_only,
                };
                let code = prro::admin::run_add_operator_outcome(
                    &config,
                    inn,
                    name,
                    key_path,
                    fiscal_number,
                    options,
                    outcome_codes,
                )
                .await;
                if code != 0 {
                    std::process::exit(code);
                }
                Ok(())
            }
            AdminCmd::AddOperator {
                config,
                inn,
                name,
                key_path,
                fiscal_number,
                ..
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
                port,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_add_fn_on_port(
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
                    port,
                )
                .await,
                "add-fn",
            ),
            AdminCmd::SetListener {
                config,
                fiscal_number,
                port,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_listener(&config, fiscal_number, port)
                    .await
                    .map(drop),
                "set-listener",
            ),
            AdminCmd::SetNetwork {
                config,
                fiscal_number,
                state,
            } => {
                let command = prro::admin_w4_z0::on_or_off(&state).map(CallerCommand::SetNetwork);
                caller_dispatch(&config, &fiscal_number, command, "set-network").await
            }
            AdminCmd::SetCallerKeyRequired {
                config,
                fiscal_number,
                state,
            } => {
                let command =
                    prro::admin_w4_z0::on_or_off(&state).map(CallerCommand::SetKeyRequired);
                caller_dispatch(&config, &fiscal_number, command, "set-caller-key-required").await
            }
            AdminCmd::CallerKey { cmd } => match cmd {
                CallerKeyCmd::Add {
                    config,
                    fiscal_number,
                    label,
                } => {
                    let command = Ok(CallerCommand::AddKey { label });
                    caller_dispatch(&config, &fiscal_number, command, "caller-key add").await
                }
                CallerKeyCmd::Revoke {
                    config,
                    fiscal_number,
                    key_id,
                } => {
                    let command = Ok(CallerCommand::RevokeKey { key_id });
                    caller_dispatch(&config, &fiscal_number, command, "caller-key revoke").await
                }
                CallerKeyCmd::List {
                    config,
                    fiscal_number,
                } => {
                    let command = Ok(CallerCommand::ListKeys);
                    caller_dispatch(&config, &fiscal_number, command, "caller-key list").await
                }
            },
            AdminCmd::SetOrigins {
                config,
                fiscal_number,
                origins,
            } => {
                let command = Ok(CallerCommand::SetOrigins(origins));
                caller_dispatch(&config, &fiscal_number, command, "set-origins").await
            }
            AdminCmd::Tls { cmd } => tls_dispatch(cmd).await,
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
            AdminCmd::Problems {
                config,
                fiscal_number,
                ack,
            } => match prro::problems::report::run_cli(&config, fiscal_number, ack).await {
                Ok(text) => {
                    print!("{text}");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("prro admin problems: {e}");
                    std::process::exit(2);
                }
            },
            AdminCmd::Telemetry { config, level } => {
                match prro::telemetry::consent::run_cli(&config, level).await {
                    Ok(text) => {
                        print!("{text}");
                        Ok(())
                    }
                    Err(e) => {
                        eprintln!("prro admin telemetry: {e}");
                        std::process::exit(2);
                    }
                }
            }
            AdminCmd::SetCashCarry {
                config,
                fiscal_number,
                mode,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_cash_carry(&config, fiscal_number, &mode).await,
                "set-cash-carry",
            ),
            AdminCmd::SetCashRounding {
                config,
                fiscal_number,
                mode,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_cash_rounding(&config, fiscal_number, &mode).await,
                "set-cash-rounding",
            ),
            AdminCmd::SetHeader {
                config,
                fiscal_number,
                name,
                point_name,
                address,
                tax_number,
                vat_number,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_header(
                    &config,
                    fiscal_number,
                    prro::admin_w4_z0::HeaderChange {
                        org_name: name,
                        point_name,
                        address,
                        tax_number,
                        vat_number,
                    },
                )
                .await
                .map(|changed| {
                    if !changed {
                        eprintln!("the header is already so: nothing was changed");
                    }
                }),
                "set-header",
            ),
            AdminCmd::SetExciseSale {
                config,
                fiscal_number,
                allowed,
                whole_bottles,
            } => w4z0_dispatch(
                prro::admin_w4_z0::run_set_excise_sale(
                    &config,
                    fiscal_number,
                    allowed.as_deref(),
                    whole_bottles.as_deref(),
                )
                .await,
                "set-excise-sale",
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

/// Runs a command about who may call a register, prints what it says, then as [`w4z0_dispatch`].
async fn caller_dispatch(
    config: &std::path::Path,
    fiscal_number: &str,
    command: Result<CallerCommand, prro::admin_w4_z0::CfgAdminError>,
    cmd_name: &str,
) -> anyhow::Result<()> {
    let result = match command {
        Ok(command) => prro::admin_w4_z0::run_caller_command(config, fiscal_number, command).await,
        Err(refused) => Err(refused),
    };
    w4z0_dispatch(result.map(|said| print!("{said}")), cmd_name)
}

/// Runs a command about HTTPS on a register's listener, as [`caller_dispatch`].
async fn tls_dispatch(cmd: TlsCmd) -> anyhow::Result<()> {
    let (config, fiscal_number, command, name) = match cmd {
        TlsCmd::On {
            config,
            fiscal_number,
            names,
        } => (config, fiscal_number, TlsCommand::On { names }, "tls on"),
        TlsCmd::Off {
            config,
            fiscal_number,
        } => (config, fiscal_number, TlsCommand::Off, "tls off"),
        TlsCmd::Show {
            config,
            fiscal_number,
        } => (config, fiscal_number, TlsCommand::Show, "tls show"),
        TlsCmd::UseFiles {
            config,
            fiscal_number,
            cert,
            key,
        } => {
            let command = TlsCommand::UseFiles { cert, key };
            (config, fiscal_number, command, "tls use-files")
        }
        TlsCmd::Renew {
            config,
            fiscal_number,
            names,
        } => {
            let command = TlsCommand::Renew { names };
            (config, fiscal_number, command, "tls renew")
        }
        TlsCmd::ExportCert {
            config,
            fiscal_number,
            out,
        } => {
            let command = TlsCommand::ExportCert { out };
            (config, fiscal_number, command, "tls export-cert")
        }
    };
    let result = prro::admin_tls::run_tls_command(&config, &fiscal_number, command).await;
    w4z0_dispatch(result.map(|said| print!("{said}")), name)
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
