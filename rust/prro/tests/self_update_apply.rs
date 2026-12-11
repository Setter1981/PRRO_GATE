//! Self-update U1 — the install, the start-up after it, and the rollback, with REAL files and
//! REAL child processes (`prro::update::apply`, `docs/operations/self-update.md`).
//!
//! The "new program" of a good update is this build's own gateway binary
//! (`CARGO_BIN_EXE_prro`, copied into the staging directory): its `update-preflight` runs the
//! real migrations on a copy of the backup. The failure cases use small shell scripts (a
//! program that exits non-zero, hangs, reports another version, prints no verdict) and a file
//! that is not a program at all. The "current program" is a script that does nothing — the
//! swap and the rollback are checked by its bytes.
//!
//! The ledger is made by the production write path (ingress handler → staged pipeline) over a
//! tax service that accepts everything: a shift opened and receipts issued, so the update
//! crosses an OPEN shift. Unix only (shell-script stubs, hard links).

#![cfg(unix)]
// Row tuples read back from the ledger for comparison.
#![allow(clippy::type_complexity)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, Protocol};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::handle_command;
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::update::apply::{
    self, InstallOptions, InstallOutcome, Layout, Staged, StartAction, Step,
};
use prro::update::manifest::{sha256_file, Release, Urgency, Version};
use prro::update::state::{self, Phase};

const FN: &str = "4000000001";
const CASHIER: &str = "upd-cashier";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
const OLD_PROGRAM: &[u8] = b"#!/bin/sh\n# the old program\nexit 0\n";

// ─── the tax service and the keys ──────────────────────────────────────────

#[derive(Default)]
struct AcceptAll {
    seq: AtomicUsize,
    last_sfn: Mutex<String>,
}

#[async_trait]
impl DpsChannel for AcceptAll {
    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let sfn = format!("UPD-SFN-{}", self.seq.fetch_add(1, Ordering::SeqCst));
        *self.last_sfn.lock().unwrap() = sfn.clone();
        Ok(CheckAck {
            id: sfn,
            id_sign: vec![],
            data_sign: vec![],
        })
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::RawSendObservation,
    ) {
        let legacy = self.send_chk(envelope).await;
        let observation = prro::transports::dps::dto::observe_faithful_from_legacy(&legacy);
        (legacy, observation)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: self.last_sfn.lock().unwrap().clone(),
            id_sign: vec![],
            data_sign: vec![0xDE; 64],
        })
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Transport("stub: no ping".into()))
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Err(DpsError::Transport("stub: no status".into()))
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("stub: no operator list".into()))
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Transport("stub: no offline codes".into()))
    }
}

struct FixtureLoader;
#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = common::det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

// ─── the stand ─────────────────────────────────────────────────────────────

struct Stand {
    dir: tempfile::TempDir,
    config: PathBuf,
    layout: Layout,
    idem: AtomicUsize,
}

fn write_exe(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Stand {
    /// Config on disk, the current program (a do-nothing script), a migrated pair of
    /// databases with one register.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("var");
        std::fs::create_dir_all(&data).unwrap();
        let s = |p: &Path| p.display().to_string();
        let config = dir.path().join("prro.toml");
        std::fs::write(
            &config,
            format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
                 secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n\
                 \n[updates]\nrestart = \"exit\"\n",
                s(&data.join("main.db")),
                s(&data.join("secure.db"))
            ),
        )
        .unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("prro");
        write_exe(&exe, OLD_PROGRAM);
        let cfg = AppConfig::from_toml(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let layout = Layout {
            exe,
            staging_dir: cfg.updates.staging_dir_for(&cfg.database.db_path),
            db_path: cfg.database.db_path.clone(),
            secure_db_path: cfg.database.secure_db_path.clone(),
        };
        let stand = Self {
            dir,
            config,
            layout,
            idem: AtomicUsize::new(0),
        };
        let app = stand.boot().await;
        fn_cfg::insert(
            app.db(),
            &fn_cfg::NewFnConfig {
                fiscal_number: FN.into(),
                tax_number: "12345678".into(),
                vat_payer_inn: None,
                fiscal_mode: FiscalMode::Test,
                org_name: None,
                point_name: None,
                org_address: None,
                tsp_enabled: false,
                offline_enabled: true,
                national_check_enabled: false,
                min_offline_codes: 0,
                max_offline_codes: 0,
            },
        )
        .await
        .unwrap();
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: CASHIER.into(),
                fiscal_number: FN.into(),
                name: "Cashier".into(),
                key_path: "/nonexistent/upd.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").unwrap(),
            },
        )
        .await
        .unwrap();
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
             backend_profile_id, transport_profile_id, next_z_report_number) \
             VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't', 1)",
        )
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
        close(app).await;
        stand
    }

    fn cfg(&self) -> AppConfig {
        AppConfig::from_toml(&std::fs::read_to_string(&self.config).unwrap()).unwrap()
    }

    async fn boot(&self) -> App {
        App::boot(self.cfg()).await.expect("boot")
    }

    /// Issue documents through the production path, then stop (pools closed, lock released) —
    /// what the service's graceful stop leaves behind.
    async fn issue(&self, commands: &[(&str, &str)]) {
        let app = self.boot().await;
        let registry = BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            Arc::new(AcceptAll::default()) as Arc<dyn DpsChannel>,
            &FixtureLoader,
        )
        .await
        .unwrap();
        let write_path = production_write_path(app.clone(), Arc::new(registry));
        for (command_type, payload) in commands {
            let n = self.idem.fetch_add(1, Ordering::SeqCst);
            let cmd: CanonicalCommand = serde_json::from_str(&format!(
                r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}",
                    "idempotency_key":"upd-{n}","cashier_id":"{CASHIER}","department":null,
                    "return_check_number":null,"payload":{payload}}}"#
            ))
            .unwrap();
            let r = handle_command(
                &cmd,
                FN,
                DriverId::new("drv-upd").unwrap(),
                Protocol::Rest,
                app.db(),
                app.db_secure(),
                &*write_path,
            )
            .await;
            assert_eq!(r.http_status, 200, "{command_type}: {r:?}");
        }
        app.write_path_tasks().close();
        app.write_path_tasks().wait().await;
        drop(write_path);
        close(app).await;
    }

    fn options(&self, timeout: Duration, interrupt_after: Option<Step>) -> InstallOptions {
        InstallOptions {
            config_path: self.config.clone(),
            preflight_timeout: timeout,
            // Pretend an older running version: the package is this build.
            from_version: v("0.0.1"),
            interrupt_after,
        }
    }

    /// `program` copied into the staging directory as a verified package of `version`.
    fn stage(&self, program: &Path, version: &str, urgency: Urgency) -> Staged {
        std::fs::create_dir_all(&self.layout.staging_dir).unwrap();
        let package = self.layout.staging_dir.join(format!("prro-{version}.pkg"));
        std::fs::copy(program, &package).unwrap();
        Staged {
            release: Release {
                version: v(version),
                urgency,
                package_url: "pkg".into(),
                package_size: std::fs::metadata(&package).unwrap().len(),
                package_sha256: sha256_file(&package).unwrap(),
                min_from_version: None,
                issued_at: "2026-12-11T00:00:00Z".into(),
                notes: String::new(),
                target: prro::update::BUILD_TARGET.into(),
            },
            package,
        }
    }

    fn stub(&self, name: &str, body: &str) -> PathBuf {
        let p = self.dir.path().join(name);
        write_exe(&p, format!("#!/bin/sh\n{body}\n").as_bytes());
        p
    }

    fn phase(&self) -> Option<Phase> {
        state::load(&self.layout.state_file())
            .unwrap()
            .map(|s| s.phase)
    }

    fn exe_bytes(&self) -> Vec<u8> {
        std::fs::read(&self.layout.exe).unwrap()
    }

    /// The fiscal ledger, as a comparable value (documents, shifts, node state).
    async fn ledger(&self) -> String {
        let pool = prro::db::open_pool_no_migrate(&self.layout.db_path)
            .await
            .unwrap();
        let docs: Vec<(i64, String, String, Option<Vec<u8>>, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT lnd, doc_type, state, unsigned_xml_sha256, previous_hash \
             FROM fiscal_documents ORDER BY lnd",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let shifts: Vec<(Vec<u8>, String)> =
            sqlx::query_as("SELECT shift_id, state FROM shifts ORDER BY serial")
                .fetch_all(&pool)
                .await
                .unwrap();
        let node: Vec<(String, String, i64, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT mode, shift_state, next_lnd, last_known_unsigned_xml_sha256 FROM node_state",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        format!("{docs:?}\n{shifts:?}\n{node:?}")
    }

    async fn audit_events(&self) -> Vec<String> {
        let pool = prro::db::open_pool_no_migrate(&self.layout.db_path)
            .await
            .unwrap();
        let e: Vec<String> = sqlx::query_scalar(
            "SELECT event_type FROM audit_log WHERE entity_type = 'update' ORDER BY audit_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        e
    }

    /// A row the NEW program's start would have written (as its migrations change the
    /// database): a rollback must take it away; after `confirmed` it must stay.
    async fn mark_written_by_new_program(&self) {
        let pool = prro::db::open_pool_no_migrate(&self.layout.db_path)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO audit_log (entity_type, entity_id, event_type, severity) \
             VALUES ('test', 'x', 'WRITTEN_BY_NEW_PROGRAM', 'INFO')",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    async fn has_new_program_mark(&self) -> bool {
        let pool = prro::db::open_pool_no_migrate(&self.layout.db_path)
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'WRITTEN_BY_NEW_PROGRAM'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        n > 0
    }
}

async fn close(app: App) {
    app.db().close().await;
    app.db_secure().close().await;
    drop(app);
}

fn v(s: &str) -> Version {
    s.parse().unwrap()
}

fn gateway() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_prro"))
}

const SHIFT_OPEN: (&str, &str) = (
    "SHIFT_OPEN",
    r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#,
);
const SELL: (&str, &str) = (
    "SELL",
    r#"{"direction":"SALE",
        "goods":[{"name":"Bread","quantity_milli":1000,"price_kopecks":10000,
                  "tax_group_1":1,"tax_group_2":0,"article_code":42}],
        "payments":[{"type":"CASH","amount_kopecks":10000}],
        "totals":{"sale_kopecks":10000,"return_kopecks":0}}"#,
);

// ─── pre-flight failures: nothing swapped, the ledger untouched ─────────────

#[tokio::test(flavor = "multi_thread")]
async fn every_kind_of_preflight_failure_changes_nothing() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let ledger_before = stand.ledger().await;
    let version = prro::update::RUNNING_VERSION;
    let not_a_program = stand.dir.path().join("not-a-program");
    std::fs::write(&not_a_program, [0x00u8, 0x01, 0x02, 0x03, 0xFF]).unwrap();
    let wrong_version = "echo 'PRRO_UPDATE_PREFLIGHT {\"contract\":1,\"ok\":true,\
                         \"version\":\"9.9.9\",\"stage\":\"done\",\"error\":null,\
                         \"main_schema\":1,\"secure_schema\":1}'";
    let cases: Vec<(&str, PathBuf, Duration, &str)> = vec![
        (
            "exits non-zero",
            stand.stub("fails", "exit 3"),
            Duration::from_secs(30),
            "exited",
        ),
        (
            "hangs",
            stand.stub("hangs", "exec sleep 30"),
            Duration::from_secs(2),
            "did not finish",
        ),
        (
            "is not a program",
            not_a_program,
            Duration::from_secs(30),
            "could not be started",
        ),
        (
            "reports another version",
            stand.stub("liar", wrong_version),
            Duration::from_secs(30),
            "says it is 9.9.9",
        ),
        (
            "prints no verdict",
            stand.stub("silent", "exit 0"),
            Duration::from_secs(30),
            "no pre-flight verdict",
        ),
    ];
    for (what, program, timeout, expected) in cases {
        let staged = stand.stage(&program, version, Urgency::Urgent);
        let outcome = apply::install(&stand.layout, &staged, &stand.options(timeout, None)).await;
        match &outcome {
            InstallOutcome::NotInstalled(reason) => {
                assert!(reason.contains(expected), "{what}: {reason}")
            }
            other => panic!("{what}: {other:?}"),
        }
        assert_eq!(
            stand.exe_bytes(),
            OLD_PROGRAM,
            "{what}: the current program stays"
        );
        assert!(!stand.layout.previous().exists(), "{what}");
        assert!(!stand.layout.incoming().exists(), "{what}");
        assert!(
            !staged.package.exists(),
            "{what}: a failed package is discarded"
        );
        assert_eq!(stand.phase(), Some(Phase::NotInstalled), "{what}");
        assert_eq!(
            stand.ledger().await,
            ledger_before,
            "{what}: the ledger is untouched"
        );
        // A start after it serves the old program as always.
        assert_eq!(
            apply::on_start(&stand.layout).await,
            Ok(StartAction::Proceed)
        );
    }
    let events = stand.audit_events().await;
    assert_eq!(
        events
            .iter()
            .filter(|e| *e == "UPDATE_PREFLIGHT_FAILED")
            .count(),
        5,
        "{events:?}"
    );
    assert!(!events.iter().any(|e| e == "UPDATE_SWAPPED"));
}

// ─── the rules, again, after the stop ───────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn after_the_stop_the_install_looks_again() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    // A normal release over an open shift: refused, nothing backed up or swapped.
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Normal);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert!(
        matches!(&outcome, InstallOutcome::NotInstalled(r) if r.contains("shift")),
        "{outcome:?}"
    );
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
    assert!(!stand.layout.backups_dir().exists());
    // A document resting before its signature: even an urgent release is refused.
    let pool = prro::db::open_pool_no_migrate(&stand.layout.db_path)
        .await
        .unwrap();
    sqlx::query("UPDATE fiscal_documents SET state = 'SIGNED' WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert!(
        matches!(&outcome, InstallOutcome::NotInstalled(r) if r.contains("not yet signed")),
        "{outcome:?}"
    );
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
}

// ─── the happy path over an open shift ─────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn an_urgent_update_over_an_open_shift_and_the_next_receipt_chains_on() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL, SELL]).await;
    let ledger_before = stand.ledger().await;
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Swapped);
    assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
    assert_eq!(std::fs::read(stand.layout.previous()).unwrap(), OLD_PROGRAM);
    assert_eq!(stand.phase(), Some(Phase::AwaitingConfirmation));
    assert_eq!(
        stand.ledger().await,
        ledger_before,
        "the install itself writes no ledger row"
    );

    // The new program's start: counted, booted (migrations), confirmed before serving.
    assert_eq!(
        apply::on_start(&stand.layout).await,
        Ok(StartAction::ConfirmAfterBoot)
    );
    let app = stand.boot().await;
    assert_eq!(apply::confirm(&stand.layout, app.db()).await, Ok(true));
    close(app).await;
    assert_eq!(stand.phase(), Some(Phase::Confirmed));
    assert_eq!(
        apply::on_start(&stand.layout).await,
        Ok(StartAction::Proceed)
    );

    // The shift goes on: the next receipt is in the same shift, the chain unbroken.
    stand.issue(&[SELL]).await;
    let pool = prro::db::open_pool_no_migrate(&stand.layout.db_path)
        .await
        .unwrap();
    let docs: Vec<(
        i64,
        String,
        Vec<u8>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        String,
    )> = sqlx::query_as(
        "SELECT lnd, doc_type, shift_id, unsigned_xml_sha256, previous_hash, state \
             FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(&pool)
    .await
    .unwrap();
    let shifts: Vec<String> = sqlx::query_scalar("SELECT state FROM shifts")
        .fetch_all(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(docs.len(), 4, "{docs:?}");
    assert_eq!(shifts, ["OPENED"]);
    for w in docs.windows(2) {
        assert_eq!(w[1].0, w[0].0 + 1, "lnd continues");
        assert_eq!(w[1].2, w[0].2, "same shift");
        assert_eq!(w[1].4, w[0].3, "previous_hash = the predecessor's hash");
    }
    assert!(docs.iter().all(|d| d.5 == "ACK"), "{docs:?}");
    let events = stand.audit_events().await;
    for e in [
        "UPDATE_INSTALL_STARTED",
        "UPDATE_BACKED_UP",
        "UPDATE_PREFLIGHT_PASSED",
        "UPDATE_SWAPPED",
        "UPDATE_CONFIRMED",
    ] {
        assert!(events.iter().any(|x| x == e), "{e} in {events:?}");
    }
}

// ─── interruption at every step boundary ───────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_power_loss_at_any_step_leaves_one_whole_version() {
    for step in [
        Step::Quiesced,
        Step::BackedUp,
        Step::PreflightPassed,
        Step::MovedCurrent,
        Step::Swapped,
    ] {
        let stand = Stand::new().await;
        stand.issue(&[SHIFT_OPEN, SELL]).await;
        let ledger_before = stand.ledger().await;
        let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
        let outcome = apply::install(
            &stand.layout,
            &staged,
            &stand.options(Duration::from_secs(120), Some(step)),
        )
        .await;
        assert_eq!(outcome, InstallOutcome::Interrupted(step));
        // The next start, whichever program is in place.
        let action = apply::on_start(&stand.layout).await.unwrap();
        let new_bytes = std::fs::read(gateway()).unwrap();
        match step {
            Step::Swapped => {
                assert_eq!(action, StartAction::ConfirmAfterBoot, "{step:?}");
                assert_eq!(
                    stand.exe_bytes(),
                    new_bytes,
                    "{step:?}: the new program, whole"
                );
                assert_eq!(stand.phase(), Some(Phase::AwaitingConfirmation));
            }
            _ => {
                assert_eq!(action, StartAction::Proceed, "{step:?}");
                assert_eq!(
                    stand.exe_bytes(),
                    OLD_PROGRAM,
                    "{step:?}: the old program, whole"
                );
                assert!(!stand.layout.incoming().exists(), "{step:?}");
                assert_eq!(stand.phase(), Some(Phase::NotInstalled), "{step:?}");
            }
        }
        // Either way the database is the one the program in place expects: untouched.
        assert_eq!(stand.ledger().await, ledger_before, "{step:?}");
    }
}

// ─── a start that fails after the swap; the cap; nothing after confirmed ───

async fn swapped_stand() -> (Stand, String) {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let ledger = stand.ledger().await;
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Swapped);
    (stand, ledger)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_program_that_never_confirms_is_rolled_back_after_the_cap() {
    let (stand, ledger_before) = swapped_stand().await;
    for attempt in 1..=apply::MAX_START_ATTEMPTS {
        assert_eq!(
            apply::on_start(&stand.layout).await,
            Ok(StartAction::ConfirmAfterBoot),
            "attempt {attempt}"
        );
        // Each failed start may have migrated the database.
        stand.mark_written_by_new_program().await;
    }
    assert_eq!(
        apply::on_start(&stand.layout).await,
        Ok(StartAction::RolledBack)
    );
    assert_eq!(
        stand.exe_bytes(),
        OLD_PROGRAM,
        "the previous program is back"
    );
    assert!(!stand.layout.previous().exists());
    assert_eq!(
        std::fs::read(stand.layout.failed()).unwrap(),
        std::fs::read(gateway()).unwrap(),
        "the failed program is kept aside"
    );
    assert!(
        !stand.has_new_program_mark().await,
        "the pre-update database is back"
    );
    assert_eq!(stand.ledger().await, ledger_before);
    assert_eq!(stand.phase(), Some(Phase::RolledBack));
    let events = stand.audit_events().await;
    assert_eq!(
        events.last().map(String::as_str),
        Some("UPDATE_ROLLED_BACK")
    );
    // What was live is set aside, never deleted.
    let set_aside = std::fs::read_dir(stand.layout.db_path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".before-restore-"))
        .count();
    assert!(set_aside >= 2, "both databases set aside");
    // And the old program then starts as always.
    assert_eq!(
        apply::on_start(&stand.layout).await,
        Ok(StartAction::Proceed)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn after_confirmed_nothing_restores_the_old_database() {
    let (stand, _) = swapped_stand().await;
    assert_eq!(
        apply::on_start(&stand.layout).await,
        Ok(StartAction::ConfirmAfterBoot)
    );
    let app = stand.boot().await;
    assert_eq!(apply::confirm(&stand.layout, app.db()).await, Ok(true));
    close(app).await;
    stand.mark_written_by_new_program().await;
    let confirmed = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert!(apply::rollback(&stand.layout, confirmed, "asked anyway")
        .await
        .is_err());
    for _ in 0..(apply::MAX_START_ATTEMPTS + 2) {
        assert_eq!(
            apply::on_start(&stand.layout).await,
            Ok(StartAction::Proceed)
        );
    }
    assert!(
        stand.has_new_program_mark().await,
        "the new program's database stays"
    );
    assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
    assert_eq!(stand.phase(), Some(Phase::Confirmed));
}

/// The real binary, started as the program now in place, on a database it cannot open:
/// it rolls itself back (program + database) and exits for a restart.
#[tokio::test(flavor = "multi_thread")]
async fn the_real_program_rolls_itself_back_when_its_start_fails() {
    let (stand, ledger_before) = swapped_stand().await;
    // The new program's start fails: its database is damaged (as a bad migration might).
    let main = stand.layout.db_path.clone();
    std::fs::write(&main, vec![0x5Au8; 16 * 1024]).unwrap();
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(state::with_suffix(&main, suffix));
    }
    let out = std::process::Command::new(&stand.layout.exe)
        .args(["serve", "--config"])
        .arg(&stand.config)
        .env("RUST_LOG", "error")
        .output()
        .expect("the program in place starts");
    assert_eq!(
        out.status.code(),
        Some(prro::update::restart::EXIT_CODE_RESTART),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stand.phase(), Some(Phase::RolledBack));
    assert_eq!(
        stand.exe_bytes(),
        OLD_PROGRAM,
        "the previous program is back"
    );
    assert_eq!(
        stand.ledger().await,
        ledger_before,
        "the pre-update database is back"
    );
}

/// The real binary, started as the program now in place, confirms (supervisor off: at once).
#[tokio::test(flavor = "multi_thread")]
async fn the_real_program_confirms_itself_at_its_start() {
    let (stand, _) = swapped_stand().await;
    let mut child = std::process::Command::new(&stand.layout.exe)
        .args(["serve", "--config"])
        .arg(&stand.config)
        .env("RUST_LOG", "error")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while stand.phase() != Some(Phase::Confirmed) {
        assert!(
            std::time::Instant::now() < deadline,
            "not confirmed in time"
        );
        assert!(child.try_wait().unwrap().is_none(), "the program stopped");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
    assert!(stand
        .audit_events()
        .await
        .iter()
        .any(|e| e == "UPDATE_CONFIRMED"));
}
