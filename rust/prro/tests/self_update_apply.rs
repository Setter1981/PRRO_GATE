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
    self, FailureKind, InstallOptions, InstallOutcome, Layout, Staged, StartAction, StartFailure,
    Step,
};
use prro::update::manifest::{sha256_file, Release, TrustRoot, Urgency, Version};
use prro::update::second_signature::SecondSignature;
use prro::update::state::{self, Phase};

/// A test trust for a release signed by `public` (the old rule's one key) and countersigned by
/// `second` (`.sig2`): the rehearsal root is the two of them — two needed.
fn trust_of(public: [u8; 32], second: [u8; 32]) -> prro::update::Trust {
    prro::update::Trust::for_test(vec![public], v("0.0.1"), prro::update::BUILD_TARGET)
        .with_root(TrustRoot::rehearsal(vec![public, second]))
}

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
            second_signature: SecondSignature::Enough { keys: 2, needed: 2 },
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

impl Stand {
    /// The main process lock, as a start takes it before it reads the update state.
    fn lock(&self) -> prro::runtime::singleton::PidLock {
        prro::runtime::singleton::acquire(&self.layout.db_path).expect("the process lock")
    }
}

/// A start's update side, under the process lock (as `update::serve` runs it).
async fn start(stand: &Stand) -> Result<StartAction, StartFailure> {
    let held = stand.lock();
    apply::on_start(&stand.layout, &held).await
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
    // Review N2: an "ok" verdict of a contract this program does not read is not accepted.
    let other_contract = format!(
        "echo 'PRRO_UPDATE_PREFLIGHT {{\"contract\":2,\"ok\":true,\"version\":\"{version}\",\
         \"stage\":\"done\",\"error\":null,\"main_schema\":1,\"secure_schema\":1}}'"
    );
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
        (
            "speaks another contract",
            stand.stub("other-contract", &other_contract),
            Duration::from_secs(30),
            "contract",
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
        assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
    }
    let events = stand.audit_events().await;
    assert_eq!(
        events
            .iter()
            .filter(|e| *e == "UPDATE_PREFLIGHT_FAILED")
            .count(),
        6,
        "{events:?}"
    );
    assert!(!events.iter().any(|e| e == "UPDATE_SWAPPED"));
}

/// A new program that passes its pre-flight but is gone when it is to be renamed into place
/// (it removes itself): the install stops with the current program where it was, no
/// `.previous` is left (it would later be taken for the trace of a swap), and the pre-flight's
/// database copies are not left in the staging directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_program_gone_at_the_swap_leaves_no_previous_and_no_copies() {
    let stand = Stand::new().await;
    let version = prro::update::RUNNING_VERSION;
    let vanishing = stand.stub(
        "vanishing",
        &format!(
            "rm -f \"$0\"\necho 'PRRO_UPDATE_PREFLIGHT {{\"contract\":1,\"ok\":true,\
             \"version\":\"{version}\",\"stage\":\"done\",\"error\":null,\"main_schema\":1,\
             \"secure_schema\":1}}'"
        ),
    );
    let staged = stand.stage(&vanishing, version, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    match &outcome {
        InstallOutcome::NotInstalled(reason) => assert!(
            reason.contains("renaming the new program into place"),
            "{reason}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM, "the current program stays");
    assert!(
        !stand.layout.previous().exists(),
        "no .previous is left behind"
    );
    let copies: Vec<String> = std::fs::read_dir(&stand.layout.staging_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("preflight-"))
        .collect();
    assert!(
        copies.is_empty(),
        "the pre-flight's copies are left: {copies:?}"
    );
    assert_eq!(stand.phase(), Some(Phase::NotInstalled));
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
}

/// Without room for the backups (each database twice and a margin) the install does not
/// begin: nothing is backed up, nothing pre-flighted, nothing swapped. The secure database's
/// file is made to LOOK as large as the free space — a sparse length, no real bytes.
#[tokio::test(flavor = "multi_thread")]
async fn without_room_for_the_backups_the_install_does_not_begin() {
    let stand = Stand::new().await;
    std::fs::create_dir_all(&stand.layout.staging_dir).unwrap();
    let available = prro::update::fetch::available_space(&stand.layout.staging_dir).unwrap();
    // The free space of a busy machine moves while the test runs (other tests delete their
    // temporary files): with a length of just `available`, space freed in the meantime let
    // the install begin (seen on a nearly full CI runner, 2026-12-13). Where a sparse length
    // costs nothing, ask for far more than can be freed; Windows allocates the length, so
    // there it stays the free space itself.
    let looks_like = if cfg!(windows) {
        available
    } else {
        available.saturating_mul(4).max(1 << 36)
    };
    // The stand's own connection to the secure database may still be closing in the background
    // (a pool's `close()` is not a barrier for the files), and SQLite's last close checkpoints
    // and TRUNCATES the database file back to its real size — undoing the length set below, so
    // the install found room and began (the second cause of the same red, 2026-12-13). The
    // `-wal` file goes only after that checkpoint: wait for it to be gone first.
    let wal = {
        let mut p = stand.layout.secure_db_path.clone().into_os_string();
        p.push("-wal");
        std::path::PathBuf::from(p)
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while wal.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the stand's secure database is still open: {} exists",
            wal.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stand.layout.secure_db_path)
        .unwrap()
        .set_len(looks_like)
        .unwrap();
    // A program that would fail its pre-flight: should the install begin, it ends there.
    let fails = stand.stub("fails", "exit 3");
    let staged = stand.stage(&fails, prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    match &outcome {
        InstallOutcome::NotInstalled(reason) => assert!(
            reason.contains("not enough free space for the backups"),
            "{reason} (the secure database's file is now {} bytes, was made to look {looks_like})",
            std::fs::metadata(&stand.layout.secure_db_path)
                .map(|m| m.len())
                .unwrap_or(0)
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
    let backups: Vec<_> = std::fs::read_dir(stand.layout.backups_dir())
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(backups.is_empty(), "{backups:?}");
    let events = stand.audit_events().await;
    assert!(
        !events.iter().any(|e| e == "UPDATE_BACKED_UP"),
        "{events:?}"
    );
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
    // A request between the abort of a send that never left and its offline re-issue: its own
    // document ABORTED (no longer in flight), its inbox row still PROCESSING — even an urgent
    // release is refused.
    let pool = prro::db::open_pool_no_migrate(&stand.layout.db_path)
        .await
        .unwrap();
    for sql in [
        "UPDATE fiscal_documents SET state = 'ABORTED' WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)",
        "UPDATE ingress_inbox SET status = 'PROCESSING' WHERE request_id = \
         (SELECT request_id FROM fiscal_documents WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents))",
    ] {
        let done = sqlx::query(sql).execute(&pool).await.unwrap();
        assert_eq!(done.rows_affected(), 1, "{sql}");
    }
    pool.close().await;
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert!(
        matches!(&outcome, InstallOutcome::NotInstalled(r)
            if r.contains("abort") && r.contains("offline re-issue")),
        "{outcome:?}"
    );
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
    assert!(!stand.layout.backups_dir().exists());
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
    assert_eq!(start(&stand).await, Ok(StartAction::ConfirmAfterBoot));
    let app = stand.boot().await;
    assert_eq!(apply::confirm(&stand.layout, app.db()).await, Ok(true));
    close(app).await;
    assert_eq!(stand.phase(), Some(Phase::Confirmed));
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));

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
        let action = start(&stand).await.unwrap();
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
            start(&stand).await,
            Ok(StartAction::ConfirmAfterBoot),
            "attempt {attempt}"
        );
        // Each failed start may have migrated the database.
        stand.mark_written_by_new_program().await;
    }
    assert_eq!(start(&stand).await, Ok(StartAction::RolledBack));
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
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
}

/// The first start after an update is ordinary — no warning, which the problem journal would count
/// as our defect; a second one means the new program did not come up, and warns.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_repeated_start_of_a_new_program_warns() {
    use tracing_subscriber::layer::SubscriberExt;
    let (stand, _) = swapped_stand().await;
    let _log = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(prro::telemetry::logs::ErrorCountLayer),
    );
    let warned = || -> u64 {
        prro::telemetry::logs::snapshot()
            .iter()
            .filter(|s| s.target == "prro::update")
            .map(|s| s.count)
            .sum()
    };
    for warnings in 0..apply::MAX_START_ATTEMPTS {
        assert_eq!(start(&stand).await, Ok(StartAction::ConfirmAfterBoot));
        assert_eq!(warned(), u64::from(warnings));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn after_confirmed_nothing_restores_the_old_database() {
    let (stand, _) = swapped_stand().await;
    assert_eq!(start(&stand).await, Ok(StartAction::ConfirmAfterBoot));
    let app = stand.boot().await;
    assert_eq!(apply::confirm(&stand.layout, app.db()).await, Ok(true));
    close(app).await;
    stand.mark_written_by_new_program().await;
    let confirmed = state::load(&stand.layout.state_file()).unwrap().unwrap();
    let held = stand.lock();
    let refused = apply::rollback(&stand.layout, confirmed, "asked anyway", &held).await;
    drop(held);
    assert!(refused.is_err());
    for _ in 0..(apply::MAX_START_ATTEMPTS + 2) {
        assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
    }
    assert!(
        stand.has_new_program_mark().await,
        "the new program's database stays"
    );
    assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
    assert_eq!(stand.phase(), Some(Phase::Confirmed));
}

/// Make the new program's start fail the way a bad migration does: an applied migration's
/// checksum no longer matches (the database itself stays readable).
async fn break_a_migration(stand: &Stand) -> (i64, Vec<u8>) {
    let pool = prro::db::open_pool_no_migrate(&stand.layout.db_path)
        .await
        .unwrap();
    let original: (i64, Vec<u8>) = sqlx::query_as(
        "SELECT version, checksum FROM _sqlx_migrations ORDER BY version DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = ?")
        .bind(original.0)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    original
}

/// The real binary, started as the program now in place, whose start fails: every failed
/// start is ONE attempt (exit for a restart, nothing rolled back — review R2-5); the start
/// past the cap rolls back (program + database) and exits for a restart.
#[tokio::test(flavor = "multi_thread")]
async fn the_real_program_rolls_itself_back_when_its_start_fails() {
    let (stand, ledger_before) = swapped_stand().await;
    break_a_migration(&stand).await;
    let start = || {
        std::process::Command::new(&stand.layout.exe)
            .args(["serve", "--config"])
            .arg(&stand.config)
            .env("RUST_LOG", "error")
            .output()
            .expect("the program in place starts")
    };
    for attempt in 1..=apply::MAX_START_ATTEMPTS {
        let out = start();
        assert_eq!(
            out.status.code(),
            Some(prro::update::restart::EXIT_CODE_RESTART),
            "attempt {attempt}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
        assert_eq!(
            (st.phase, st.attempts),
            (Phase::AwaitingConfirmation, attempt)
        );
        assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
    }
    let out = start();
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
    // The program writes the confirmed state first and its journal record after: wait for
    // both before stopping it (stopped between the two, the record was missing — seen on a
    // loaded CI runner, 2026-12-13).
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let confirmed = stand.phase() == Some(Phase::Confirmed)
            && stand
                .audit_events()
                .await
                .iter()
                .any(|e| e == "UPDATE_CONFIRMED");
        if confirmed {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "not confirmed and recorded in time (state: {:?})",
            stand.phase()
        );
        assert!(child.try_wait().unwrap().is_none(), "the program stopped");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
}

// ─── review B1: the stopped service lets go of the database ─────────────────

/// The registry over the stand's register, on the accept-all tax service.
async fn stub_registry(app: &App) -> Arc<BindingsRegistry> {
    Arc::new(
        BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            Arc::new(AcceptAll::default()) as Arc<dyn DpsChannel>,
            &FixtureLoader,
        )
        .await
        .unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_service_lets_go_of_the_database_when_it_stops() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let app = stand.boot().await;
    let controller = prro::update::controller::UpdateController::new(
        stand.cfg().updates.clone(),
        stand.layout.clone(),
        prro::update::Trust::production(),
        stand.config.clone(),
    );
    app.attach_updates(controller.clone());
    let registry = stub_registry(&app).await;
    prro::runtime::supervisor::run_with_registry(app, registry, async {
        tokio::time::sleep(Duration::from_millis(500)).await;
    })
    .await
    .unwrap();
    // The app (its process lock, its pools) is gone with the service: the install can take
    // the database. A cycle app -> controller -> probe -> app kept it alive for good.
    let lock = prro::runtime::singleton::acquire(&stand.layout.db_path);
    assert!(
        lock.is_ok(),
        "the stopped service still holds the database: {lock:?}"
    );
}

/// A shell script that answers the pre-flight as a good new program of `version` would.
fn good_preflight_stub(dir: &Path, version: &str, ran_from: &Path) -> PathBuf {
    let p = dir.join("good-new-program");
    write_exe(
        &p,
        format!(
            "#!/bin/sh\necho \"$0\" > '{}'\necho 'PRRO_UPDATE_PREFLIGHT {{\"contract\":1,\"ok\":true,\
             \"version\":\"{version}\",\"stage\":\"done\",\"error\":null,\"main_schema\":1,\
             \"secure_schema\":1}}'\n",
            ran_from.display()
        )
        .as_bytes(),
    );
    p
}

/// The whole service with the supervisor ON: the operator checks and installs through the
/// control channel; the service stops, the install takes the database, the new program is
/// swapped in and the service hands over to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_serving_gateway_installs_an_allowed_update_end_to_end() {
    serving_round_trip(false).await;
}

/// Review R2-4: an install that changed nothing because the database is still held by this
/// process hands over to a fresh process of the same program (never exits leaving the register
/// down).
#[tokio::test(flavor = "multi_thread")]
async fn a_database_still_held_after_the_stop_hands_over_to_a_fresh_process() {
    serving_round_trip(true).await;
}

/// A start that confirmed an earlier update (it awaited confirmation, as the program a swap put
/// in place does) serves, then installs the next update like any start: the install the
/// operator asked for is carried out — not skipped by a hand-over as if the start had failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_confirmed_an_update_installs_the_next_one() {
    serving_round_trip_from(false, true).await;
}

async fn serving_round_trip(hold_after_stop: bool) {
    serving_round_trip_from(hold_after_stop, false).await;
}

async fn serving_round_trip_from(hold_after_stop: bool, pending_confirmation: bool) {
    use prro::update::controller::UpdateRequest;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("var");
    std::fs::create_dir_all(&data).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("prro");
    write_exe(&exe, OLD_PROGRAM);
    let version = prro::update::RUNNING_VERSION;
    let package = good_preflight_stub(dir.path(), version, &dir.path().join("ran-from"));
    let package_bytes = std::fs::read(&package).unwrap();

    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    let manifest = prro::update::manifest::manifest_for_package(
        &package,
        &prro::update::manifest::ReleaseFacts {
            version: v(version),
            urgency: Urgency::Urgent,
            package_url: "pkg".into(),
            target: prro::update::BUILD_TARGET.into(),
            min_from_version: None,
            notes: String::new(),
            issued_at: chrono::Utc::now().to_rfc3339(),
        },
    )
    .unwrap();
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let signature = prro::update::manifest::sign_manifest(&pkcs8, &manifest_bytes).unwrap();
    let (second, second_public) = prro::update::manifest::generate_key_pair().unwrap();
    let countersigned = prro::update::manifest::sign_manifest(&second, &manifest_bytes).unwrap();
    let server = MockServer::start().await;
    for (p, body) in [
        ("/rel/manifest.json", manifest_bytes.clone()),
        ("/rel/manifest.json.sig", signature.into_bytes()),
        ("/rel/manifest.json.sig2", countersigned.into_bytes()),
        ("/rel/pkg", package_bytes.clone()),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
    }
    let db = data.join("main.db");
    let config = dir.path().join("prro.toml");
    std::fs::write(
        &config,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n\n\
             [supervisor]\nenabled = true\n\n[supervisor.dps]\nendpoint = \"http://127.0.0.1:9\"\n\n\
             [updates]\nenabled = true\nmanifest_url = \"{}/rel/manifest.json\"\nrestart = \"exit\"\n",
            db.display(),
            data.join("secure.db").display(),
            server.uri()
        ),
    )
    .unwrap();
    let options = prro::update::serve::ServeOptions {
        exe: exe.clone(),
        trust: trust_of(public, second_public),
        start_lock_wait: Duration::from_secs(5),
    };
    if pending_confirmation {
        // The program a swap put in place starts over the databases the install backed up:
        // they are there (a start of an update not finished over a missing one is refused).
        prro::db::open_pool(&db).await.unwrap().close().await;
        prro::db::open_secure_pool(&data.join("secure.db"))
            .await
            .unwrap()
            .close()
            .await;
        state::store(
            &state::state_file_for(&exe),
            &state::UpdateState {
                schema_version: state::STATE_SCHEMA_VERSION,
                phase: Phase::AwaitingConfirmation,
                from_version: "0.0.1".into(),
                to_version: "0.0.9".into(),
                urgency: "urgent".into(),
                package: None,
                package_sha256: None,
                issued_at: None,
                backup_main: None,
                backup_secure: None,
                db_path: db.clone(),
                secure_db_path: data.join("secure.db"),
                attempts: 0,
                db_restored: false,
                last_result: None,
                updated_at: String::new(),
                failed_package: None,
                rollback_retries: None,
            },
        )
        .unwrap();
    }
    let serving = tokio::spawn({
        let config = config.clone();
        async move { prro::update::serve::serve_gateway(&config, std::future::pending(), options).await }
    });
    // The service is up once its control channel has published its key.
    let key_file = prro::runtime::control::key_file_path(&db);
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !key_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the service did not come up"
        );
        assert!(
            !serving.is_finished(),
            "the service stopped: {:?}",
            serving.await
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if pending_confirmation {
        // It confirmed before it served.
        assert_eq!(
            state::load(&state::state_file_for(&exe))
                .unwrap()
                .map(|s| s.phase),
            Some(Phase::Confirmed)
        );
    }
    let checked = prro::runtime::control::call_update(&db, UpdateRequest::Check)
        .await
        .unwrap();
    assert_eq!(checked.exit_code, 0, "{checked:?}");
    // Review R2-4: something of THIS process still holds the database after the stop (as a
    // write path the grace cut short would) — simulated by the settings lock, which the
    // process lock respects.
    let stray = hold_after_stop
        .then(|| prro::runtime::singleton::acquire_for_settings(&db).expect("beside the service"));
    let installing = prro::runtime::control::call_update(&db, UpdateRequest::Install)
        .await
        .unwrap();
    assert_eq!(installing.exit_code, 0, "{installing:?}");
    let ended = tokio::time::timeout(Duration::from_secs(120), serving)
        .await
        .expect("the service ends for the hand-over")
        .unwrap();
    assert_eq!(
        ended,
        Ok(prro::update::serve::AfterServe::HandOver {
            mode: prro::config::RestartMode::Exit,
            program: exe.clone(),
        }),
        "a hand-over in both cases — never a stop that leaves the register down"
    );
    if stray.is_some() {
        // Nothing was installed; a fresh process of the SAME program takes over.
        assert_eq!(std::fs::read(&exe).unwrap(), OLD_PROGRAM);
        // The install could not take the database: it changed nothing, not even the state.
        assert_eq!(state::load(&state::state_file_for(&exe)).unwrap(), None);
        return;
    }
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        package_bytes,
        "the new program is in place"
    );
    let state = state::load(&state::state_file_for(&exe)).unwrap().unwrap();
    assert_eq!(state.phase, Phase::AwaitingConfirmation);
    // Review S5: the pre-flight ran the very file that was renamed into place, from there.
    let ran_from = std::fs::read_to_string(dir.path().join("ran-from")).unwrap();
    assert_eq!(
        ran_from.trim(),
        Layout::for_program(
            &AppConfig::from_toml(&std::fs::read_to_string(&config).unwrap()).unwrap(),
            exe.clone()
        )
        .incoming()
        .display()
        .to_string()
    );
}

// ─── review B2: a busy lock, a second instance, a foreign phase, newer documents ───

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_start_that_finds_the_database_busy_changes_nothing() {
    let (stand, ledger_before) = swapped_stand().await;
    let before = state::load(&stand.layout.state_file()).unwrap().unwrap();
    // Another process holds the database (a command, a second instance).
    let other = stand.lock();
    let options = prro::update::serve::ServeOptions {
        exe: stand.layout.exe.clone(),
        trust: prro::update::Trust::production(),
        start_lock_wait: Duration::from_secs(1),
    };
    let r =
        prro::update::serve::serve_gateway(&stand.config, std::future::pending(), options).await;
    assert!(
        matches!(&r, Err((code, _)) if *code == prro::update::serve::EXIT_DATABASE_BUSY),
        "{r:?}"
    );
    drop(other);
    // Nothing was counted, rolled back or changed.
    let after = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!(after.phase, Phase::AwaitingConfirmation);
    assert_eq!(after.attempts, before.attempts);
    assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
    assert_eq!(stand.ledger().await, ledger_before);
    assert!(!stand
        .audit_events()
        .await
        .iter()
        .any(|e| e == "UPDATE_ROLLED_BACK"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_over_documents_issued_after_the_backup_is_refused() {
    let (stand, _) = swapped_stand().await;
    // The ledger moved on after the pre-update backup (a bug that served unconfirmed).
    stand.issue(&[SELL]).await;
    let ledger_now = stand.ledger().await;
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    let held = stand.lock();
    let r = apply::rollback(&stand.layout, st, "test: a failed start", &held).await;
    drop(held);
    // A refusal needs a person: never "start me again".
    assert!(
        matches!(&r, Err(e) if e.kind == FailureKind::NeedsAPerson && e.message.contains("refused")),
        "{r:?}"
    );
    assert_eq!(
        stand.ledger().await,
        ledger_now,
        "the issued document stays"
    );
    assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
    assert_eq!(stand.phase(), Some(Phase::RollbackRefused));
    assert!(stand
        .audit_events()
        .await
        .iter()
        .any(|e| e == "UPDATE_ROLLBACK_REFUSED"));
    // And nothing starts until the operator decides.
    assert!(matches!(start(&stand).await, Err(e) if e.kind == FailureKind::NeedsAPerson));
}

// ─── review S3: the real probe over a real ledger ───────────────────────────

/// The service's own probe reads every in-flight state and the shift rule from a ledger with
/// documents in it (a probe that always reported "quiet" passed every earlier test).
#[tokio::test(flavor = "multi_thread")]
async fn the_service_probe_sees_every_in_flight_state_and_every_unclosed_shift() {
    use prro::update::controller::{QuietProbe, ServiceProbe};
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL, SELL]).await;
    let app = stand.boot().await;
    let runner = prro::operator_actions::ActionRunner::command_line(app.clone());
    let probe = ServiceProbe::new(&app, &runner);
    let s = probe.snapshot().await.unwrap();
    assert_eq!(s.documents_in_flight, 0);
    assert_eq!(
        s.unclosed_shifts,
        vec![(FN.to_string(), "OPENED".to_string())]
    );
    assert_eq!((s.write_paths_running, s.operator_actions_running), (0, 0));
    let set_last = |state: &'static str| {
        let pool = app.db().clone();
        async move {
            sqlx::query(
                "UPDATE fiscal_documents SET state = ? \
                 WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)",
            )
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    for (state, in_flight) in [
        ("PREPARED", 1),
        ("SIGNED", 1),
        ("ENCRYPTED", 1),
        ("SENDING", 1),
        ("SENT", 0),
        ("OFFLINE_LOCAL_ACK", 0),
        ("ERROR_RETRYABLE", 0),
        ("ACK", 0),
    ] {
        set_last(state).await;
        assert_eq!(
            probe.snapshot().await.unwrap().documents_in_flight,
            in_flight,
            "{state}"
        );
    }
    for (shift_state, unclosed) in [
        ("CLOSED", false),
        ("ERROR", false),
        ("CLOSING", true),
        ("REQUIRES_MANUAL_RECONCILIATION", true),
        ("OPENED", true),
    ] {
        sqlx::query("UPDATE shifts SET state = ?")
            .bind(shift_state)
            .execute(app.db())
            .await
            .unwrap();
        assert_eq!(
            !probe.snapshot().await.unwrap().unclosed_shifts.is_empty(),
            unclosed,
            "{shift_state}"
        );
    }
    close(app).await;
}

// ─── review S1: the state file never falls behind the files ────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_state_file_that_cannot_be_written_stops_the_swap() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    // The state file cannot be written (its temporary name is taken by a folder).
    std::fs::create_dir_all(state::with_suffix(&stand.layout.state_file(), ".tmp")).unwrap();
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert!(
        matches!(&outcome, InstallOutcome::NotInstalled(r) if r.contains("state file")),
        "{outcome:?}"
    );
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
    assert!(!stand.layout.previous().exists());
    assert!(!stand.layout.incoming().exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_swap_is_decided_by_the_program_in_place_not_by_the_files() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), Some(Step::MovedCurrent)),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Interrupted(Step::MovedCurrent));
    // The rename of the new program failed and was cleaned up, but the state stayed
    // `swapping` and `.previous` stayed: the files look "swapped".
    std::fs::remove_file(stand.layout.incoming()).unwrap();
    assert!(stand.layout.previous().exists());
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
    assert_eq!(stand.phase(), Some(Phase::NotInstalled));
    assert!(
        !stand.layout.previous().exists(),
        "no trace of a swap is left"
    );
}

/// Round-2 note: a `swapping` state without the package's hash cannot be decided — the start
/// stops (fail closed) instead of guessing "not swapped".
#[tokio::test(flavor = "multi_thread")]
async fn a_swapping_state_without_the_package_hash_stops_the_start() {
    let stand = Stand::new().await;
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), Some(Step::MovedCurrent)),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Interrupted(Step::MovedCurrent));
    let mut st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    st.package_sha256 = None;
    state::store(&stand.layout.state_file(), &st).unwrap();
    let r = start(&stand).await;
    assert!(
        matches!(&r, Err(e) if e.kind == FailureKind::NeedsAPerson && e.message.contains("package_sha256")),
        "{r:?}"
    );
    assert_eq!(stand.phase(), Some(Phase::Swapping), "nothing decided");
}

// ─── review R2-1 (b): every fiscal fact a rollback must never lose ──────────

/// A consistent copy of a database (`VACUUM INTO`, as the backup takes it).
async fn vacuum_copy(from: &Path, to: &Path) {
    let pool = prro::db::open_pool_no_migrate(from).await.unwrap();
    sqlx::query(&format!("VACUUM INTO '{}'", to.display()))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

/// Copy both databases into `to`.
async fn copy_pair(main: &Path, secure: &Path, to: &Path) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(to).unwrap();
    let (m, s) = (to.join("main.db"), to.join("secure.db"));
    vacuum_copy(main, &m).await;
    vacuum_copy(secure, &s).await;
    (m, s)
}

async fn exec(db: &Path, sql: &str) {
    let pool = prro::db::open_pool_no_migrate(db).await.unwrap();
    sqlx::query(sql).execute(&pool).await.unwrap();
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_fiscal_fact_changed_after_the_backup_is_seen() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let (live_main, live_secure) = (&stand.layout.db_path, &stand.layout.secure_db_path);
    let backup = copy_pair(live_main, live_secure, &stand.dir.path().join("backup")).await;
    // Every case works on a fresh copy of the live pair.
    let mut n = 0;
    let mut fresh = || {
        n += 1;
        stand.dir.path().join(format!("live-{n}"))
    };
    let compare = |live: (PathBuf, PathBuf)| {
        let backup = backup.clone();
        async move {
            prro::update::apply::facts_not_in_backup((&live.0, &backup.0), (&live.1, &backup.1))
                .await
        }
    };
    let live = copy_pair(live_main, live_secure, &fresh()).await;
    assert_eq!(
        compare(live).await,
        Ok(None),
        "the same databases: nothing differs"
    );
    let cases: [(&str, bool, &str); 9] = [
        ("a document's tax-service number", true,
         "UPDATE fiscal_documents SET server_fiscal_no = 'X' WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)"),
        ("a document's state", true,
         "UPDATE fiscal_documents SET state = 'SENT' WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)"),
        ("the register's mode", true, "UPDATE node_state SET mode = 'OFFLINE'"),
        ("the chain seed", true, "UPDATE node_state SET last_known_unsigned_xml_sha256 = randomblob(32)"),
        ("a chain seed transition (T=112)", true,
         "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
          VALUES ('4000000001', 3, randomblob(32), 'T112')"),
        ("the offline-code pool", true,
         "INSERT INTO offline_codes (fiscal_number, code_lnd, dps_code) VALUES ('4000000001', 999, 'C')"),
        ("a shift's state", true, "UPDATE shifts SET state = 'CLOSING'"),
        ("an offline session", true,
         "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
          VALUES (randomblob(16), '4000000001', 'OPEN', '2026-12-12T00:00:00Z')"),
        ("an operator (secure database)", false,
         "UPDATE operators SET key_path = '/elsewhere/key.dat'"),
    ];
    for (what, main, sql) in cases {
        let live = copy_pair(live_main, live_secure, &fresh()).await;
        exec(if main { &live.0 } else { &live.1 }, sql).await;
        let seen = compare(live).await;
        assert!(matches!(&seen, Ok(Some(_))), "{what}: {seen:?}");
    }
    // A register only in the live ledger.
    let live = copy_pair(live_main, live_secure, &fresh()).await;
    let pool = prro::db::open_pool_no_migrate(&live.0).await.unwrap();
    fn_cfg::insert(
        &pool,
        &fn_cfg::NewFnConfig {
            fiscal_number: "4000000002".into(),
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
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id, next_z_report_number) \
         VALUES ('4000000002', 'ONLINE', 'CLOSED', NULL, 1, 'b', 't', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    assert!(
        matches!(compare(live).await, Ok(Some(_))),
        "a register only live"
    );
    // A live database that cannot be read: an error — the rollback refuses on it.
    let live = copy_pair(live_main, live_secure, &fresh()).await;
    std::fs::write(&live.0, vec![0x5Au8; 16 * 1024]).unwrap();
    assert!(compare(live).await.is_err(), "unreadable live ledger");
}

/// An EMPTY backup (the update went in before anything was issued) and a ledger that has
/// documents since: refused. And an unreadable live ledger refuses the rollback.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_refuses_over_an_empty_backup_and_over_an_unreadable_ledger() {
    let stand = Stand::new().await;
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Swapped);
    stand.issue(&[SHIFT_OPEN]).await;
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    let held = stand.lock();
    let r = apply::rollback(&stand.layout, st, "test", &held).await;
    drop(held);
    assert!(
        matches!(&r, Err(e) if e.kind == FailureKind::NeedsAPerson && e.message.contains("refused")),
        "{r:?}"
    );
    assert_eq!(stand.phase(), Some(Phase::RollbackRefused));

    let (stand, _) = swapped_stand().await;
    std::fs::write(&stand.layout.db_path, vec![0x5Au8; 16 * 1024]).unwrap();
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(state::with_suffix(&stand.layout.db_path, suffix));
    }
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    let held = stand.lock();
    let r = apply::rollback(&stand.layout, st, "test", &held).await;
    drop(held);
    assert!(
        matches!(&r, Err(e) if e.kind == FailureKind::NeedsAPerson && e.message.contains("refused")),
        "{r:?}"
    );
    assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
}

// ─── review R2-5: one failed start is one attempt ──────────────────────────

fn serve_options(stand: &Stand) -> prro::update::serve::ServeOptions {
    prro::update::serve::ServeOptions {
        exe: stand.layout.exe.clone(),
        trust: prro::update::Trust::production(),
        start_lock_wait: Duration::from_secs(5),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transient_failed_start_is_tried_again_and_then_confirmed() {
    let (stand, ledger_before) = swapped_stand().await;
    let (version, checksum) = break_a_migration(&stand).await;
    let r = prro::update::serve::serve_gateway(
        &stand.config,
        std::future::pending(),
        serve_options(&stand),
    )
    .await;
    assert!(
        matches!(r, Ok(prro::update::serve::AfterServe::HandOver { .. })),
        "{r:?}"
    );
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!((st.phase, st.attempts), (Phase::AwaitingConfirmation, 1));
    assert_eq!(
        stand.exe_bytes(),
        std::fs::read(gateway()).unwrap(),
        "not rolled back"
    );
    // The cause goes away (the checksum is the program's again): the next start confirms.
    let pool = prro::db::open_pool_no_migrate(&stand.layout.db_path)
        .await
        .unwrap();
    sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
        .bind(checksum)
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let r =
        prro::update::serve::serve_gateway(&stand.config, async {}, serve_options(&stand)).await;
    assert_eq!(r, Ok(prro::update::serve::AfterServe::Stopped));
    assert_eq!(stand.phase(), Some(Phase::Confirmed));
    assert_eq!(stand.ledger().await, ledger_before);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_starts_roll_back_only_past_the_cap() {
    let (stand, _) = swapped_stand().await;
    break_a_migration(&stand).await;
    for attempt in 1..=apply::MAX_START_ATTEMPTS {
        let r = prro::update::serve::serve_gateway(
            &stand.config,
            std::future::pending(),
            serve_options(&stand),
        )
        .await;
        assert!(
            matches!(r, Ok(prro::update::serve::AfterServe::HandOver { .. })),
            "{r:?}"
        );
        let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
        assert_eq!(
            (st.phase, st.attempts),
            (Phase::AwaitingConfirmation, attempt)
        );
    }
    let r = prro::update::serve::serve_gateway(
        &stand.config,
        std::future::pending(),
        serve_options(&stand),
    )
    .await;
    assert!(
        matches!(r, Ok(prro::update::serve::AfterServe::HandOver { .. })),
        "{r:?}"
    );
    assert_eq!(stand.phase(), Some(Phase::RolledBack));
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
}

// ─── a package that failed is not taken again by itself; old backups are pruned ───

/// How often the source was asked for `p`.
async fn requests_for(server: &wiremock::MockServer, p: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == p)
        .count()
}

/// The `update` audit rows of `event` in the database at `db`.
async fn update_events(db: &Path, event: &str) -> usize {
    let pool = prro::db::open_pool_no_migrate(db).await.unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE entity_type = 'update' AND event_type = ?",
    )
    .bind(event)
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    n as usize
}

/// When a package was remembered as failed.
fn when(f: &state::FailedPackage) -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339(&f.at).unwrap_or_else(|e| panic!("{f:?}: {e}"))
}

/// The files in a folder (none when it is missing).
fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Defect: a release whose new program FAILED its pre-flight was taken again at every check —
/// downloaded, the service stopped, both databases backed up, the pre-flight failed again.
/// Now the next checks do not take it: no second download, no second stop, no second backup;
/// the operator's explicit `check --retry-failed` gives it exactly one more attempt (downloaded,
/// the service stops, backed up, pre-flighted), and when that fails too it is refused again.
/// The whole service, supervisor on, through the control channel.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_preflight_is_not_tried_again_until_the_operator_asks() {
    use prro::update::controller::UpdateRequest;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("var");
    std::fs::create_dir_all(&data).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("prro");
    write_exe(&exe, OLD_PROGRAM);
    let version = prro::update::RUNNING_VERSION;
    let package = dir.path().join("fails-its-preflight");
    write_exe(
        &package,
        b"#!/bin/sh\n# a new program that fails its pre-flight\nexit 3\n",
    );
    let package_bytes = std::fs::read(&package).unwrap();
    let package_hash = prro::update::manifest::to_hex(&sha256_file(&package).unwrap());

    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    let manifest = prro::update::manifest::manifest_for_package(
        &package,
        &prro::update::manifest::ReleaseFacts {
            version: v(version),
            urgency: Urgency::Urgent,
            package_url: "pkg".into(),
            target: prro::update::BUILD_TARGET.into(),
            min_from_version: None,
            notes: String::new(),
            issued_at: chrono::Utc::now().to_rfc3339(),
        },
    )
    .unwrap();
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let signature = prro::update::manifest::sign_manifest(&pkcs8, &manifest_bytes).unwrap();
    let (second, second_public) = prro::update::manifest::generate_key_pair().unwrap();
    let countersigned = prro::update::manifest::sign_manifest(&second, &manifest_bytes).unwrap();
    let server = MockServer::start().await;
    for (p, body) in [
        ("/rel/manifest.json", manifest_bytes.clone()),
        ("/rel/manifest.json.sig", signature.into_bytes()),
        ("/rel/manifest.json.sig2", countersigned.into_bytes()),
        ("/rel/pkg", package_bytes.clone()),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
    }
    let db = data.join("main.db");
    let config = dir.path().join("prro.toml");
    std::fs::write(
        &config,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n\n\
             [supervisor]\nenabled = true\n\n[supervisor.dps]\nendpoint = \"http://127.0.0.1:9\"\n\n\
             [updates]\nenabled = true\nmanifest_url = \"{}/rel/manifest.json\"\nrestart = \"exit\"\n",
            db.display(),
            data.join("secure.db").display(),
            server.uri()
        ),
    )
    .unwrap();
    let layout = Layout::for_program(
        &AppConfig::from_toml(&std::fs::read_to_string(&config).unwrap()).unwrap(),
        exe.clone(),
    );
    let options = prro::update::serve::ServeOptions {
        exe: exe.clone(),
        trust: trust_of(public, second_public),
        start_lock_wait: Duration::from_secs(5),
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn({
        let config = config.clone();
        async move {
            prro::update::serve::serve_gateway(
                &config,
                async move {
                    let _ = stopped.await;
                },
                options,
            )
            .await
        }
    });
    let key_file = prro::runtime::control::key_file_path(&db);
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !key_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the service did not come up"
        );
        assert!(!serving.is_finished(), "the service stopped");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let call = |request: UpdateRequest| {
        let db = db.clone();
        async move {
            prro::runtime::control::call_update(&db, request)
                .await
                .unwrap()
        }
    };
    // Waits until the install's pre-flight failure number `n` is recorded and the service
    // serves again (its control channel answers).
    let serving_again_after = |n: usize| {
        let db = db.clone();
        async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            loop {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the service did not serve again after failed pre-flight {n}"
                );
                if update_events(&db, "UPDATE_PREFLIGHT_FAILED").await >= n {
                    if let Ok(status) =
                        prro::runtime::control::call_update(&db, UpdateRequest::Status).await
                    {
                        return status;
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };

    // The first attempt: downloaded, installed, its pre-flight fails, the service serves again.
    let checked = call(UpdateRequest::Check).await;
    assert_eq!(checked.exit_code, 0, "{checked:?}");
    assert_eq!(requests_for(&server, "/rel/pkg").await, 1);
    let installing = call(UpdateRequest::Install).await;
    assert_eq!(installing.exit_code, 0, "{installing:?}");
    let status = serving_again_after(1).await;
    assert!(
        status.stdout.iter().any(|l| l == "state=not_installed"),
        "{status:?}"
    );
    assert!(
        status
            .stdout
            .iter()
            .any(|l| l.starts_with(&format!("failed_package={version} "))),
        "{status:?}"
    );
    let first = state::load(&layout.state_file())
        .unwrap()
        .unwrap()
        .failed_package
        .expect("the failed package is remembered");
    assert_eq!(first.package_sha256, package_hash);
    assert_eq!(first.why, state::failure::PREFLIGHT_FAILED);
    assert_eq!(
        files_in(&layout.backups_dir()).len(),
        2,
        "one set of backups"
    );
    assert_eq!(update_events(&db, "UPDATE_INSTALL_STARTED").await, 1);

    // The next checks: refused before anything is downloaded; one audit row, not one per check.
    for _ in 0..2 {
        let refused = call(UpdateRequest::Check).await;
        assert_eq!(refused.exit_code, 69, "{refused:?}");
        let line = refused.stderr.join("\n");
        assert!(line.contains("not tried again"), "{line}");
        assert!(line.contains("--retry-failed"), "{line}");
    }
    assert_eq!(
        requests_for(&server, "/rel/pkg").await,
        1,
        "downloaded again"
    );
    assert_eq!(update_events(&db, "UPDATE_NOT_RETRIED").await, 1);
    // Nothing to install: the service is not stopped, nothing is backed up.
    let nothing = call(UpdateRequest::Install).await;
    assert_eq!(nothing.exit_code, 75, "{nothing:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!serving.is_finished(), "the service stopped");
    assert_eq!(update_events(&db, "UPDATE_INSTALL_STARTED").await, 1);
    assert_eq!(files_in(&layout.backups_dir()).len(), 2, "backed up again");

    // The operator asks for one more attempt: it is made in full, and fails again.
    let retried = call(UpdateRequest::CheckRetryFailed).await;
    assert_eq!(retried.exit_code, 0, "{retried:?}");
    assert!(
        retried.stdout.join("\n").contains("once more"),
        "{retried:?}"
    );
    assert_eq!(requests_for(&server, "/rel/pkg").await, 2);
    let installing = call(UpdateRequest::Install).await;
    assert_eq!(installing.exit_code, 0, "{installing:?}");
    serving_again_after(2).await;
    assert_eq!(update_events(&db, "UPDATE_INSTALL_STARTED").await, 2);
    assert_eq!(
        files_in(&layout.backups_dir()).len(),
        4,
        "a second set of backups"
    );
    let again = state::load(&layout.state_file())
        .unwrap()
        .unwrap()
        .failed_package
        .expect("remembered again");
    assert_eq!(again.package_sha256, package_hash);
    assert!(when(&again) >= when(&first), "{again:?} / {first:?}");
    // And refused again, as before.
    let refused = call(UpdateRequest::Check).await;
    assert_eq!(refused.exit_code, 69, "{refused:?}");
    assert_eq!(
        requests_for(&server, "/rel/pkg").await,
        2,
        "downloaded again"
    );

    stop.send(()).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(60), serving)
        .await
        .expect("the service stops")
        .unwrap();
    assert_eq!(ended, Ok(prro::update::serve::AfterServe::Stopped));
    assert_eq!(std::fs::read(&exe).unwrap(), OLD_PROGRAM);
}

/// Defect: a release that was rolled back at start was taken again (still newer than the
/// program put back, its `issued_at` equal) — swap, failed starts, restore, over and over.
/// Now the rollback remembers its package and the old program's check does not take it:
/// nothing downloaded or staged.
#[tokio::test(flavor = "multi_thread")]
async fn a_rolled_back_release_is_not_taken_again() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let (stand, _) = swapped_stand().await;
    // Backups of four earlier installs: the rollback that ends prunes them to three of each
    // database — never the set it restored.
    let backups = stand.layout.backups_dir();
    for i in 1..=4 {
        for kind in ["main", "secure"] {
            std::fs::write(
                backups.join(format!(
                    "pre-update-0.0.{i}-{kind}-2025010{i}-000000-0a1b2c3d.db"
                )),
                "an earlier install's backup",
            )
            .unwrap();
        }
    }
    for attempt in 1..=apply::MAX_START_ATTEMPTS {
        assert_eq!(
            start(&stand).await,
            Ok(StartAction::ConfirmAfterBoot),
            "attempt {attempt}"
        );
    }
    assert_eq!(start(&stand).await, Ok(StartAction::RolledBack));
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!(st.phase, Phase::RolledBack);
    let left = files_in(&backups);
    assert_eq!(left.len(), 6, "{left:?}");
    for named in [st.backup_main.clone(), st.backup_secure.clone()] {
        let named = named.expect("the restored set");
        assert!(named.exists(), "{} was removed", named.display());
    }
    let package_hash = prro::update::manifest::to_hex(&sha256_file(&gateway()).unwrap());
    let failed = st
        .failed_package
        .clone()
        .expect("the rolled-back package is remembered");
    assert_eq!(failed.package_sha256, package_hash);
    assert_eq!(failed.why, state::failure::ROLLED_BACK);
    assert_eq!(failed.version, prro::update::RUNNING_VERSION);
    // The old program starts as always, and its check is offered the same release again.
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    let manifest = prro::update::manifest::manifest_for_package(
        &gateway(),
        &prro::update::manifest::ReleaseFacts {
            version: v(prro::update::RUNNING_VERSION),
            urgency: Urgency::Urgent,
            package_url: "pkg".into(),
            target: prro::update::BUILD_TARGET.into(),
            min_from_version: None,
            notes: String::new(),
            issued_at: st.issued_at.clone().expect("issued_at"),
        },
    )
    .unwrap();
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let sig = prro::update::manifest::sign_manifest(&pkcs8, &bytes).unwrap();
    let (second, second_public) = prro::update::manifest::generate_key_pair().unwrap();
    let sig2 = prro::update::manifest::sign_manifest(&second, &bytes).unwrap();
    let server = MockServer::start().await;
    for (p, body) in [
        ("/rel/manifest.json", bytes),
        ("/rel/manifest.json.sig", sig.into_bytes()),
        ("/rel/manifest.json.sig2", sig2.into_bytes()),
        ("/rel/pkg", b"never asked for".to_vec()),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
    }
    let controller = prro::update::controller::UpdateController::new(
        prro::config::UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
            ..prro::config::UpdatesCfg::default()
        },
        stand.layout.clone(),
        trust_of(public, second_public),
        stand.config.clone(),
    );
    let r = controller.check().await.unwrap_err();
    assert!(r.contains("not tried again"), "{r}");
    assert!(r.contains("rolled back"), "{r}");
    assert_eq!(requests_for(&server, "/rel/pkg").await, 0);
    assert!(controller.staged().is_none());
}

/// The memory's life: a pre-flight failure remembers the package (hash, release, why, when);
/// a start keeps it; the same package once more (as the operator's retry installs it) is
/// remembered again; an install of ANOTHER package keeps it until it begins replacing the
/// program (review 2026-12-20: before, it forgot it as it began), and that package, swapped in
/// and confirmed, leaves nothing remembered.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_package_is_remembered_until_another_package_is_installed() {
    let stand = Stand::new().await;
    let version = prro::update::RUNNING_VERSION;
    let failed_package = || {
        state::load(&stand.layout.state_file())
            .unwrap()
            .unwrap()
            .failed_package
    };
    let fails = stand.stub("fails", "exit 3");
    let staged = stand.stage(&fails, version, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    assert!(
        matches!(outcome, InstallOutcome::NotInstalled(_)),
        "{outcome:?}"
    );
    let first = failed_package().expect("remembered");
    assert_eq!(
        first.package_sha256,
        prro::update::manifest::to_hex(&staged.release.package_sha256)
    );
    assert_eq!(first.version, version);
    assert_eq!(first.why, state::failure::PREFLIGHT_FAILED);
    assert!(first.detail.contains("pre-flight failed"), "{first:?}");
    assert!(
        chrono::DateTime::parse_from_rfc3339(&first.at).is_ok(),
        "{first:?}"
    );
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
    assert_eq!(failed_package(), Some(first.clone()), "a start keeps it");

    let staged = stand.stage(&fails, version, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    assert!(
        matches!(outcome, InstallOutcome::NotInstalled(_)),
        "{outcome:?}"
    );
    let again = failed_package().expect("remembered again");
    assert_eq!(again.package_sha256, first.package_sha256);
    assert!(when(&again) >= when(&first), "{again:?} / {first:?}");

    // Another package: kept while its install has not begun replacing the program…
    let good = good_preflight_stub(
        stand.dir.path(),
        version,
        &stand.dir.path().join("ran-from"),
    );
    let staged = stand.stage(&good, version, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), Some(Step::Quiesced)),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Interrupted(Step::Quiesced));
    assert_eq!(stand.phase(), Some(Phase::Quiescing));
    assert_eq!(
        failed_package(),
        Some(again.clone()),
        "an install that has not begun replacing the program keeps it"
    );
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
    assert_eq!(failed_package(), Some(again.clone()), "a start keeps it");
    // …and, installed in full and confirmed, nothing is remembered.
    let staged = stand.stage(&good, version, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Swapped);
    assert_eq!(failed_package(), None);
    assert_eq!(start(&stand).await, Ok(StartAction::ConfirmAfterBoot));
    let app = stand.boot().await;
    assert_eq!(apply::confirm(&stand.layout, app.db()).await, Ok(true));
    close(app).await;
    assert_eq!(stand.phase(), Some(Phase::Confirmed));
    assert_eq!(failed_package(), None);
}

/// Defect: the pre-update backups were never pruned, beside the ledger. Now an install that
/// ends prunes them to the newest three of each database, and the set the state file names
/// stays.
#[tokio::test(flavor = "multi_thread")]
async fn pre_update_backups_are_pruned_when_an_update_ends() {
    let stand = Stand::new().await;
    let fails = stand.stub("fails", "exit 3");
    for i in 0..5 {
        // A backup's name carries its time to the second: installs in one second could not
        // be told apart by age (the set the state names would then be kept beside three
        // others). Installs are minutes apart in life; here more than a second.
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
        let staged = stand.stage(&fails, prro::update::RUNNING_VERSION, Urgency::Urgent);
        let outcome = apply::install(
            &stand.layout,
            &staged,
            &stand.options(Duration::from_secs(30), None),
        )
        .await;
        assert!(
            matches!(outcome, InstallOutcome::NotInstalled(_)),
            "{outcome:?}"
        );
    }
    let left = files_in(&stand.layout.backups_dir());
    let of = |kind: &str| {
        left.iter()
            .filter(|n| n.contains(&format!("-{kind}-")))
            .count()
    };
    assert_eq!((of("main"), of("secure")), (3, 3), "{left:?}");
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    for named in [st.backup_main.unwrap(), st.backup_secure.unwrap()] {
        assert!(named.exists(), "{} was removed", named.display());
    }
}

// ─── review 2026-12-20: the rollback's own failures ────────────────────────

/// The state file as a crash in `phase` leaves it.
fn set_phase(stand: &Stand, phase: Phase, db_restored: bool, attempts: u32) {
    let mut st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    st.phase = phase;
    st.db_restored = db_restored;
    st.attempts = attempts;
    st.last_result = Some("test: interrupted".into());
    state::store(&stand.layout.state_file(), &st).unwrap();
}

/// `db` and its companions renamed to `<db>.before-restore-<stamp>…`, as a restore sets the
/// live database aside. The database's new name.
fn set_aside(db: &Path, stamp: &str) -> PathBuf {
    let kept = state::with_suffix(db, &format!(".before-restore-{stamp}"));
    for suffix in ["", "-wal", "-shm"] {
        let from = state::with_suffix(db, suffix);
        // Not "look, then rename": a companion can be removed by a connection still closing
        // in the background between the two (this test failed so once, 2026-12-20, on a loaded
        // machine) — as `db::restore` itself does it.
        match std::fs::rename(&from, state::with_suffix(&kept, suffix)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !from.exists() => {}
            Err(e) => panic!("setting {} aside: {e}", from.display()),
        }
    }
    kept
}

/// The operator undoes [`set_aside`]: `kept` and its companions back under the name `db`.
fn put_back(kept: &Path, db: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let from = state::with_suffix(kept, suffix);
        if from.exists() {
            std::fs::rename(&from, state::with_suffix(db, suffix)).unwrap();
        }
    }
}

/// The databases set aside beside `db` (`<db name>.before-restore-…`, not their companions).
fn set_aside_beside(db: &Path) -> Vec<PathBuf> {
    let prefix = format!(
        "{}.before-restore-",
        db.file_name().unwrap().to_string_lossy()
    );
    let mut kept: Vec<PathBuf> = files_in(db.parent().unwrap())
        .into_iter()
        .filter(|n| n.starts_with(&prefix) && !n.ends_with("-wal") && !n.ends_with("-shm"))
        .map(|n| db.with_file_name(n))
        .collect();
    kept.sort();
    kept
}

/// What is in a database where none should be: its documents, for the message.
async fn documents_in(db: &Path) -> String {
    match prro::db::open_pool_no_migrate(db).await {
        Ok(pool) => {
            let n: Result<i64, _> = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents")
                .fetch_one(&pool)
                .await;
            pool.close().await;
            format!("{n:?} documents")
        }
        Err(e) => format!("not a database: {e}"),
    }
}

/// An interrupted rollback (state `rolling_back`) in every combination of "the databases
/// restored already" yes / no × `.previous` there / gone × the program in place the NEW one /
/// the OLD one (the old program finishes a rollback the new one began — the frozen state-file
/// contract). It ends in ONE whole version with its own database — the old program over the
/// pre-update backup — or, where the old program cannot be put back (no `.previous`, the new
/// program in place), in a refusal that names what the operator must do; once that is done
/// the rollback finishes. Never the new program left over the old database, called rolled back.
///
/// One test per combination — each in a process of its own: installs run at once in one
/// process can see another's spawn hold their new program's file ("text file busy").
macro_rules! interrupted_rollback {
    ($($name:ident: $restored:expr, $previous:expr, $new_in_place:expr;)*) => {
        $(
            #[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                one_interrupted_rollback($restored, $previous, $new_in_place).await;
            }
        )*
    };
}
// name: the databases restored already, `.previous` there, the NEW program in place.
interrupted_rollback! {
    an_interrupted_rollback_with_previous_and_the_new_program_finishes: false, true, true;
    an_interrupted_rollback_with_previous_and_the_old_program_finishes: false, true, false;
    an_interrupted_rollback_without_previous_over_the_new_program_refuses: false, false, true;
    an_interrupted_rollback_without_previous_over_the_old_program_finishes: false, false, false;
    a_rollback_restored_with_previous_and_the_new_program_finishes: true, true, true;
    a_rollback_restored_with_previous_and_the_old_program_finishes: true, true, false;
    a_rollback_restored_without_previous_over_the_new_program_refuses: true, false, true;
    a_rollback_restored_without_previous_over_the_old_program_finishes: true, false, false;
}

async fn one_interrupted_rollback(db_restored: bool, previous_there: bool, new_in_place: bool) {
    use prro::db::restore::{restore_one, DatabaseKind};
    let new_program = std::fs::read(gateway()).unwrap();
    let case =
        format!("restored={db_restored} previous={previous_there} new_in_place={new_in_place}");
    let (stand, ledger_before) = swapped_stand().await;
    // The new program's failed starts wrote to the live database.
    stand.mark_written_by_new_program().await;
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    if db_restored {
        // As the rollback puts them back (the live ones set aside).
        for (backup, live, kind) in [
            (&st.backup_main, &stand.layout.db_path, DatabaseKind::Main),
            (
                &st.backup_secure,
                &stand.layout.secure_db_path,
                DatabaseKind::Secure,
            ),
        ] {
            restore_one(backup.as_ref().unwrap(), live, kind, "by-the-test")
                .await
                .unwrap();
        }
    }
    let (exe, previous) = (&stand.layout.exe, stand.layout.previous());
    match (previous_there, new_in_place) {
        // As the swap left them.
        (true, true) => {}
        // The old program put in place by hand; `.previous` still there. (Renamed over it:
        // never a write into the inode a pre-flight executed — with the cases running at once
        // that was refused as "text file busy".)
        (true, false) => {
            let by_hand = exe.with_file_name("by-hand");
            write_exe(&by_hand, OLD_PROGRAM);
            std::fs::rename(&by_hand, exe).unwrap();
        }
        // `.previous` lost.
        (false, true) => std::fs::remove_file(&previous).unwrap(),
        // As the rollback puts the old program back (the new one kept as `.failed`).
        (false, false) => {
            std::fs::hard_link(exe, stand.layout.failed()).unwrap();
            std::fs::rename(&previous, exe).unwrap();
        }
    }
    set_phase(
        &stand,
        Phase::RollingBack,
        db_restored,
        apply::MAX_START_ATTEMPTS + 1,
    );
    let r = start(&stand).await;
    if previous_there || !new_in_place {
        assert_eq!(r, Ok(StartAction::RolledBack), "{case}");
    } else {
        let e = r.expect_err(&case);
        assert!(
            e.message.contains(&previous.display().to_string())
                && e.message.contains("start again"),
            "{case}: {e}"
        );
        // The old program must be put back by somebody: never "start me again".
        assert_eq!(e.kind, FailureKind::NeedsAPerson, "{case}");
        assert_eq!(
            stand.exe_bytes(),
            new_program,
            "{case}: the new program stays"
        );
        assert_eq!(stand.phase(), Some(Phase::RollingBack), "{case}");
        assert_eq!(
            stand.has_new_program_mark().await,
            !db_restored,
            "{case}: the databases as they were"
        );
        assert!(
            start(&stand).await.is_err(),
            "{case}: until the operator acts"
        );
        // The operator puts the old program back as `.previous`: it finishes.
        write_exe(&previous, OLD_PROGRAM);
        assert_eq!(start(&stand).await, Ok(StartAction::RolledBack), "{case}");
    }
    // One whole version: the old program over the pre-update database.
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM, "{case}");
    assert_eq!(stand.ledger().await, ledger_before, "{case}");
    assert!(
        !stand.has_new_program_mark().await,
        "{case}: the pre-update database"
    );
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!(st.phase, Phase::RolledBack, "{case}");
    assert_eq!(
        st.failed_package.map(|f| f.why).as_deref(),
        Some(state::failure::ROLLED_BACK),
        "{case}"
    );
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed), "{case}");
}

/// What a rollback whose copy of the backup failed leaves behind (`db::restore::restore_one`):
/// the live main database set aside, nothing under its name. Before this fix the next start
/// refused the rollback (a missing ledger cannot be compared), `resolve --retry` made the next
/// start a confirmation, and the core's start CREATED an empty main database and confirmed it —
/// the issued documents left in the set-aside file. Now no start runs over a missing database,
/// in any phase of an update not finished: each refusal names the set-aside file, changes
/// nothing, and nothing creates a database in its place. Once the operator puts it back, the
/// rollback is made again and finishes. (`resolve`: the next test.)
#[tokio::test(flavor = "multi_thread")]
async fn a_set_aside_ledger_is_never_replaced_by_a_new_one() {
    let (stand, ledger_before) = swapped_stand().await;
    stand.mark_written_by_new_program().await;
    let db = stand.layout.db_path.clone();
    let kept = set_aside(&db, "20261220-000000-0a1b2c3d");
    let names_it = |e: &str| e.contains(&kept.display().to_string());
    let serve =
        || prro::update::serve::serve_gateway(&stand.config, async {}, serve_options(&stand));
    let unchanged = |phase: Phase, attempts: u32, what: &str| {
        let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
        assert_eq!(
            (st.phase, st.attempts),
            (phase, attempts),
            "{what}: nothing changed"
        );
    };
    let starts = [
        (Phase::RollingBack, apply::MAX_START_ATTEMPTS + 1),
        // As `resolve --retry` left it before this fix.
        (Phase::AwaitingConfirmation, 0),
        (Phase::AwaitingConfirmation, apply::MAX_START_ATTEMPTS),
        (Phase::RollbackRefused, apply::MAX_START_ATTEMPTS),
        (Phase::Swapping, 0),
    ];
    for (phase, attempts) in starts {
        set_phase(&stand, phase, false, attempts);
        let r = serve().await;
        assert!(
            !db.exists(),
            "{phase:?}: a new database ({})",
            documents_in(&db).await
        );
        assert!(
            matches!(&r, Err((70, e)) if names_it(e.as_str())),
            "{phase:?}: {r:?}"
        );
        unchanged(phase, attempts, &format!("start in {phase:?}"));
    }
    // The operator puts the set-aside database back: the rollback is made again and finishes.
    put_back(&kept, &db);
    set_phase(
        &stand,
        Phase::RollingBack,
        false,
        apply::MAX_START_ATTEMPTS + 1,
    );
    let r = serve().await;
    assert!(
        matches!(r, Ok(prro::update::serve::AfterServe::HandOver { .. })),
        "{r:?}"
    );
    assert_eq!(stand.phase(), Some(Phase::RolledBack));
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
    assert_eq!(stand.ledger().await, ledger_before);
    assert!(!stand.has_new_program_mark().await);
    // What this rollback set aside is kept, never deleted.
    assert_eq!(
        set_aside_beside(&db).len(),
        1,
        "{:?}",
        files_in(db.parent().unwrap())
    );
}

/// `prro admin update resolve` over a missing main database (set aside by a failed restore):
/// neither `--retry` nor `--confirm` — each would let the next start create an empty ledger —
/// in a refused rollback or an exhausted confirmation. Refused, naming the set-aside file;
/// nothing changed, nothing created.
#[tokio::test(flavor = "multi_thread")]
async fn resolve_never_leads_to_a_start_on_a_missing_database() {
    use prro::update::apply::Resolution;
    let (stand, _) = swapped_stand().await;
    let db = stand.layout.db_path.clone();
    let kept = set_aside(&db, "20261220-000000-0a1b2c3d");
    for (phase, how) in [
        (Phase::RollbackRefused, Resolution::Retry),
        (Phase::RollbackRefused, Resolution::Confirm),
        (Phase::AwaitingConfirmation, Resolution::Retry),
    ] {
        set_phase(&stand, phase, false, apply::MAX_START_ATTEMPTS);
        let held = stand.lock();
        let r = apply::resolve(&stand.layout, &held, how).await;
        drop(held);
        assert!(
            matches!(&r, Err(e) if e.contains(&kept.display().to_string())),
            "{phase:?} {how:?}: {r:?}"
        );
        let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
        assert_eq!(
            (st.phase, st.attempts),
            (phase, apply::MAX_START_ATTEMPTS),
            "{phase:?} {how:?}: nothing changed"
        );
        assert!(!db.exists(), "{phase:?} {how:?}");
    }
}

/// The same refusal over a main database of NO bytes (the core's start takes it for a new one
/// and migrates it into an empty ledger) and over a missing SECURE database (the cashiers'
/// keys): the start of an update not finished does not go on, and names what is set aside.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_main_or_a_missing_secure_database_stops_the_start_too() {
    let (stand, _) = swapped_stand().await;
    let (db, secure) = (
        stand.layout.db_path.clone(),
        stand.layout.secure_db_path.clone(),
    );
    let kept = set_aside(&db, "20261220-000000-0a1b2c3d");
    std::fs::write(&db, b"").unwrap();
    let r = start(&stand).await;
    assert!(
        matches!(&r, Err(e) if e.kind == FailureKind::NeedsAPerson && e.message.contains(&kept.display().to_string())),
        "an empty main database: {r:?}"
    );
    assert_eq!(std::fs::metadata(&db).unwrap().len(), 0, "nothing written");
    std::fs::remove_file(&db).unwrap();
    put_back(&kept, &db);
    let kept_secure = set_aside(&secure, "20261220-000000-0a1b2c3d");
    let r = start(&stand).await;
    assert!(
        matches!(&r, Err(e) if e.message.contains(&kept_secure.display().to_string())),
        "a missing secure database: {r:?}"
    );
    assert!(!secure.exists());
    assert_eq!(stand.phase(), Some(Phase::AwaitingConfirmation));
    put_back(&kept_secure, &secure);
    assert_eq!(start(&stand).await, Ok(StartAction::ConfirmAfterBoot));
}

/// The restore REALLY fails after the live database was set aside: the copy of the backup runs
/// out of room — the program in place is started under a file-size limit (`ulimit -f`, the
/// signal ignored so a write past it fails as "file too large", like a full disk), which leaves
/// room for the state file and SQLite's companions but not for the backup's copy. No half
/// database is left under the live name (before this fix: the copy, cut at the limit). A file
/// operation of the restore that failed may pass by itself, so that start ends "start me again"
/// (75, counted in the state file); but the next start finds the live name empty and refuses —
/// a person's (70 for the service), naming the set-aside file; once it is put back the rollback
/// finishes.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_that_runs_out_of_room_leaves_no_half_ledger() {
    // 512-byte blocks (`dash`; 1 KiB where `sh` is bash): 256 KiB or 512 KiB.
    const LIMIT_BLOCKS: u64 = 512;
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    exec(
        &stand.layout.db_path,
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, \
         event_payload_json) VALUES ('test', 'filler', 'FILLER', 'INFO', \
         hex(randomblob(1048576)))",
    )
    .await;
    let ledger_before = stand.ledger().await;
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Swapped);
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    let backup = st.backup_main.clone().unwrap();
    assert!(
        std::fs::metadata(&backup).unwrap().len() > 2 * 1024 * LIMIT_BLOCKS,
        "the backup must not fit under the limit"
    );
    // The next start of the program in place is the one past the cap: it rolls back at once.
    set_phase(
        &stand,
        Phase::AwaitingConfirmation,
        false,
        apply::MAX_START_ATTEMPTS,
    );
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "trap '' XFSZ; ulimit -f {LIMIT_BLOCKS}; exec \"$0\" serve --config \"$1\""
        ))
        .arg(&stand.layout.exe)
        .arg(&stand.config)
        .env("RUST_LOG", "error")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(prro::update::restart::EXIT_CODE_RESTART),
        "{stderr}"
    );
    assert!(stderr.contains("restoring the main database"), "{stderr}");
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!((st.phase, st.db_restored), (Phase::RollingBack, false));
    assert_eq!(st.rollback_retries, Some(1));
    let db = stand.layout.db_path.clone();
    assert!(
        !db.exists(),
        "half a database under the live name: {} bytes ({})",
        std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0),
        documents_in(&db).await
    );
    let kept = set_aside_beside(&db);
    assert_eq!(kept.len(), 1, "{:?}", files_in(db.parent().unwrap()));
    let r = start(&stand).await;
    assert!(
        matches!(&r, Err(e) if e.kind == FailureKind::NeedsAPerson && e.message.contains(&kept[0].display().to_string())),
        "{r:?}"
    );
    assert!(!db.exists());
    put_back(&kept[0], &db);
    assert_eq!(start(&stand).await, Ok(StartAction::RolledBack));
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
    assert_eq!(stand.ledger().await, ledger_before);
}

/// The `rollback_retries` of the `UPDATE_ROLLED_BACK` rows in the database at `db`.
async fn rolled_back_retries(db: &Path) -> Vec<Option<i64>> {
    let pool = prro::db::open_pool_no_migrate(db).await.unwrap();
    let rows: Vec<Option<i64>> = sqlx::query_scalar(
        "SELECT json_extract(event_payload_json, '$.rollback_retries') FROM audit_log \
         WHERE entity_type = 'update' AND event_type = 'UPDATE_ROLLED_BACK' ORDER BY audit_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows
}

/// A rollback that stops on a file operation of its own — the rename that puts the old program
/// back, refused by the file system (a folder in the program's place: on Linux that rename fails
/// at once, as a file held longer than the rename waits fails on Windows) — ends the start
/// "start me again": `serve` returns 75, the Windows service ends without reporting "stopped"
/// (the service manager starts it again), counted in the state file; the databases are restored
/// already and the state is `rolling_back`. The obstacle passes, and the NEXT start finishes the
/// rollback from where it stopped: `rolled_back`, the old program in place, the new one kept as
/// `.failed`, the databases NOT restored a second time, ONE `UPDATE_ROLLED_BACK` row that says
/// it took a retry; `attempts` keeps its meaning.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_stopped_by_a_file_that_may_pass_is_finished_by_the_next_start() {
    use prro::update::restart::{service_end, ServiceEnd, EXIT_CODE_RESTART};
    use prro::update::serve::AfterServe;
    let (stand, ledger_before) = swapped_stand().await;
    stand.mark_written_by_new_program().await;
    let new_program = std::fs::read(gateway()).unwrap();
    // The next start is the one past the cap: it rolls back.
    set_phase(
        &stand,
        Phase::AwaitingConfirmation,
        false,
        apply::MAX_START_ATTEMPTS,
    );
    let exe = stand.layout.exe.clone();
    let meanwhile = exe.with_file_name("the-new-program-meanwhile");
    std::fs::rename(&exe, &meanwhile).unwrap();
    std::fs::create_dir(&exe).unwrap();
    let serve =
        || prro::update::serve::serve_gateway(&stand.config, async {}, serve_options(&stand));
    let restored_sets = || {
        [&stand.layout.db_path, &stand.layout.secure_db_path].map(|db| set_aside_beside(db).len())
    };

    let r = serve().await;
    assert!(
        matches!(&r, Err((code, e)) if *code == EXIT_CODE_RESTART
            && e.starts_with("rollback: the previous program: ")),
        "{r:?}"
    );
    let never = |_: &Path| -> std::io::Result<()> { panic!("no helper for this end") };
    assert_eq!(service_end(&r, never), ServiceEnd::RestartByServiceManager);
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!(
        (st.phase, st.db_restored, st.rollback_retries),
        (Phase::RollingBack, true, Some(1))
    );
    assert_eq!(st.attempts, apply::MAX_START_ATTEMPTS + 1);
    assert_eq!(
        std::fs::read(stand.layout.previous()).unwrap(),
        OLD_PROGRAM,
        "the old program waits as .previous"
    );
    assert_eq!(restored_sets(), [1, 1], "both databases restored");
    assert!(!stand.has_new_program_mark().await);
    assert!(rolled_back_retries(&stand.layout.db_path).await.is_empty());

    // What held the file lets go: the next start goes on from where the rollback stopped.
    std::fs::remove_dir(&exe).unwrap();
    std::fs::rename(&meanwhile, &exe).unwrap();
    let r = serve().await;
    assert!(matches!(r, Ok(AfterServe::HandOver { .. })), "{r:?}");
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!(
        (st.phase, st.db_restored, st.rollback_retries),
        (Phase::RolledBack, true, Some(1))
    );
    assert_eq!(st.attempts, apply::MAX_START_ATTEMPTS + 1);
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM, "the old program is back");
    assert_eq!(
        std::fs::read(stand.layout.failed()).unwrap(),
        new_program,
        "the failed program is kept aside"
    );
    assert!(!stand.layout.previous().exists());
    assert_eq!(restored_sets(), [1, 1], "the databases restored once");
    assert_eq!(stand.ledger().await, ledger_before);
    assert!(!stand.has_new_program_mark().await);
    assert_eq!(
        rolled_back_retries(&stand.layout.db_path).await,
        vec![Some(1)],
        "one row however many starts it took"
    );
    // And the old program then starts as always.
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
}

// ─── review 2026-12-20: a rollback after a migration that changed the schema ───

/// A database's schema (every row of `sqlite_master`) and its migration list (every row of
/// `_sqlx_migrations`), read without changing anything.
async fn schema_and_migrations(
    db: &Path,
) -> (
    Vec<(String, String, String, Option<String>)>,
    Vec<(i64, String, String, i64, Vec<u8>, i64)>,
) {
    let options = <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(&format!(
        "sqlite:{}?mode=ro",
        db.display()
    ))
    .unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let schema =
        sqlx::query_as("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")
            .fetch_all(&pool)
            .await
            .unwrap();
    let migrations = sqlx::query_as(
        "SELECT version, description, CAST(installed_on AS TEXT), CAST(success AS INTEGER), \
         checksum, execution_time FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    (schema, migrations)
}

/// The new program's start migrated the live database FORWARD (a new table with an index, a
/// column added to an existing table, and its `_sqlx_migrations` row — as a later version's
/// migration would) and then did not come up. The rollback puts back exactly the backup's
/// schema and migration list — not only its documents — and the previous program (here this
/// build, the one that made the backup) migrates the restored database with exit 0; over the
/// forward-migrated one it refuses (an applied migration it does not know).
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_puts_back_the_schema_and_the_migrations_of_the_backup() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    // The previous program is a real gateway (this build), so its `migrate` can be run.
    std::fs::copy(gateway(), &stand.layout.exe).unwrap();
    let staged = stand.stage(&gateway(), prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(120), None),
    )
    .await;
    assert_eq!(outcome, InstallOutcome::Swapped);
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    let (backup_main, backup_secure) = (st.backup_main.unwrap(), st.backup_secure.unwrap());
    let backup = schema_and_migrations(&backup_main).await;
    let backup_secure_schema = schema_and_migrations(&backup_secure).await;
    // The new program's migration, applied to the LIVE database.
    for sql in [
        "CREATE TABLE u_new_version_table (id INTEGER PRIMARY KEY, note TEXT NOT NULL)",
        "CREATE INDEX ix_u_new_version_note ON u_new_version_table(note)",
        "ALTER TABLE fiscal_documents ADD COLUMN u_new_version_column TEXT",
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (90001, 'a migration of the new version', 1, X'00', 0)",
    ] {
        exec(&stand.layout.db_path, sql).await;
    }
    let migrated = schema_and_migrations(&stand.layout.db_path).await;
    assert_ne!(migrated.0, backup.0, "the live schema moved forward");
    assert_ne!(
        migrated.1, backup.1,
        "the live migration list moved forward"
    );
    let migrate_with = |program: &Path| {
        std::process::Command::new(program)
            .args(["migrate", "--config"])
            .arg(&stand.config)
            .env("RUST_LOG", "error")
            .output()
            .unwrap()
    };
    // The previous program refuses the ledger as the new one left it.
    let refused = migrate_with(&stand.layout.previous());
    assert_ne!(refused.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("90001"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    for attempt in 1..=apply::MAX_START_ATTEMPTS {
        assert_eq!(
            start(&stand).await,
            Ok(StartAction::ConfirmAfterBoot),
            "attempt {attempt}"
        );
    }
    assert_eq!(start(&stand).await, Ok(StartAction::RolledBack));
    let restored = schema_and_migrations(&stand.layout.db_path).await;
    assert_eq!(restored.0, backup.0, "the schema is the backup's, exactly");
    assert_eq!(
        restored.1, backup.1,
        "the migration list is the backup's, exactly"
    );
    assert_eq!(
        schema_and_migrations(&stand.layout.secure_db_path).await,
        backup_secure_schema,
        "the secure database's too"
    );
    // The previous program, back in place, migrates the restored database.
    let out = migrate_with(&stand.layout.exe);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        schema_and_migrations(&stand.layout.db_path).await,
        restored,
        "migrate found nothing to do"
    );
}

// ─── review 2026-12-20: the test seam of the Windows smoke's rollback ──────

/// `command` run to its end, but for `within` at most: `None` — it was still running then
/// (and is killed).
fn exit_within(
    mut command: std::process::Command,
    within: Duration,
) -> Option<std::process::Output> {
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + within;
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(child.wait_with_output().unwrap())
}

/// The seam `scripts/windows/update-smoke.ps1` uses to make a new program pass its pre-flight
/// and then not come up (`update::serve`, test builds only): while the file
/// `PRRO_TEST_START_FAILS_FLAG` names exists, each start of the new program is ONE failed
/// attempt — it exits for a restart, nothing is rolled back, the program stays; the start past
/// the cap rolls back. With the variable set and the file gone, the new program confirms. The
/// real program, as the smoke runs it.
#[tokio::test(flavor = "multi_thread")]
async fn the_test_seam_fails_a_pending_start_only_while_its_flag_file_is_there() {
    let (stand, ledger_before) = swapped_stand().await;
    let flag = stand.dir.path().join("start-fails.flag");
    let command = || {
        let mut c = std::process::Command::new(&stand.layout.exe);
        c.args(["serve", "--config"])
            .arg(&stand.config)
            .env("RUST_LOG", "error")
            .env("PRRO_TEST_START_FAILS_FLAG", &flag);
        c
    };
    std::fs::write(&flag, b"").unwrap();
    for attempt in 1..=apply::MAX_START_ATTEMPTS {
        let out = exit_within(command(), Duration::from_secs(60))
            .unwrap_or_else(|| panic!("attempt {attempt}: the start did not end — it served"));
        assert_eq!(
            out.status.code(),
            Some(prro::update::restart::EXIT_CODE_RESTART),
            "attempt {attempt}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
        assert_eq!(
            (st.phase, st.attempts),
            (Phase::AwaitingConfirmation, attempt)
        );
        assert_eq!(stand.exe_bytes(), std::fs::read(gateway()).unwrap());
    }
    // The file gone (the variable still set): the next start confirms — here it is the last
    // one before the cap, so take a fresh count first.
    set_phase(&stand, Phase::AwaitingConfirmation, false, 0);
    std::fs::remove_file(&flag).unwrap();
    let mut child = command()
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while stand.phase() != Some(Phase::Confirmed) {
        assert!(
            std::time::Instant::now() < deadline,
            "not confirmed (state {:?})",
            stand.phase()
        );
        assert!(child.try_wait().unwrap().is_none(), "the program stopped");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(stand.ledger().await, ledger_before);
    // And with the file there, the start past the cap rolls back (a second stand).
    let (stand, ledger_before) = swapped_stand().await;
    let flag = stand.dir.path().join("start-fails.flag");
    std::fs::write(&flag, b"").unwrap();
    set_phase(
        &stand,
        Phase::AwaitingConfirmation,
        false,
        apply::MAX_START_ATTEMPTS,
    );
    let mut past_the_cap = std::process::Command::new(&stand.layout.exe);
    past_the_cap
        .args(["serve", "--config"])
        .arg(&stand.config)
        .env("RUST_LOG", "error")
        .env("PRRO_TEST_START_FAILS_FLAG", &flag);
    let out = exit_within(past_the_cap, Duration::from_secs(60)).expect("the start ended");
    assert_eq!(
        out.status.code(),
        Some(prro::update::restart::EXIT_CODE_RESTART),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stand.phase(), Some(Phase::RolledBack));
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
    assert_eq!(stand.ledger().await, ledger_before);
}

// ─── review 2026-12-20: install fault paths ────────────────────────────────

/// An install that ended before the swap changed nothing: the reason is in the outcome, the
/// state file and the `UPDATE_ABORTED` audit row; the old program is in place, no `.previous`;
/// the ledger is as it was; no package is remembered as failed (none was tried); and the next
/// start serves the old program — the service serves again (`update::serve` treats every
/// `NotInstalled` alike).
async fn nothing_changed(stand: &Stand, outcome: &InstallOutcome, why: &str, ledger: &str) {
    match outcome {
        InstallOutcome::NotInstalled(reason) => assert!(reason.contains(why), "{why}: {reason}"),
        other => panic!("{why}: {other:?}"),
    }
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM, "{why}");
    assert!(!stand.layout.previous().exists(), "{why}");
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!(st.phase, Phase::NotInstalled, "{why}");
    assert!(
        st.last_result.as_deref().is_some_and(|r| r.contains(why)),
        "{why}: {st:?}"
    );
    assert_eq!(st.failed_package, None, "{why}: no package was tried");
    assert_eq!(stand.ledger().await, ledger, "{why}");
    let pool = prro::db::open_pool_no_migrate(&stand.layout.db_path)
        .await
        .unwrap();
    let (event, payload): (String, Option<String>) = sqlx::query_as(
        "SELECT event_type, event_payload_json FROM audit_log WHERE entity_type = 'update' \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    assert_eq!(event, "UPDATE_ABORTED", "{why}");
    assert!(
        payload.as_deref().is_some_and(|p| p.contains(why)),
        "{why}: {payload:?}"
    );
    assert_eq!(start(stand).await, Ok(StartAction::Proceed), "{why}");
}

/// The last byte of `file` changed (its length kept).
fn change_last_byte(file: &Path) {
    let mut bytes = std::fs::read(file).unwrap();
    *bytes.last_mut().unwrap() ^= 0xFF;
    std::fs::write(file, bytes).unwrap();
}

/// The backup step fails — not for want of room: `VACUUM INTO` cannot write its file (the
/// backups' folder refuses writes). Nothing is installed, nothing changed, the package is kept
/// for the next check.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_fails_installs_nothing() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let ledger = stand.ledger().await;
    let backups = stand.layout.backups_dir();
    std::fs::create_dir_all(&backups).unwrap();
    std::fs::set_permissions(&backups, std::fs::Permissions::from_mode(0o555)).unwrap();
    assert!(
        std::fs::write(backups.join("probe"), b"").is_err(),
        "the folder must refuse writes (this test cannot run as root)"
    );
    let good = good_preflight_stub(
        stand.dir.path(),
        prro::update::RUNNING_VERSION,
        &stand.dir.path().join("ran-from"),
    );
    let staged = stand.stage(&good, prro::update::RUNNING_VERSION, Urgency::Urgent);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    std::fs::set_permissions(&backups, std::fs::Permissions::from_mode(0o755)).unwrap();
    nothing_changed(
        &stand,
        &outcome,
        "backup of the main database failed",
        &ledger,
    )
    .await;
    assert!(!stand.layout.incoming().exists());
    assert!(staged.package.exists(), "the package is kept");
    assert_eq!(files_in(&backups), Vec::<String>::new());
    assert!(!stand.dir.path().join("ran-from").exists(), "nothing ran");
}

/// The copy of the backups for the pre-flight fails (a folder where the copy goes): nothing
/// was pre-flighted, so the package is neither discarded nor remembered as failed — before
/// this fix it was taken for a failed pre-flight (`UPDATE_PREFLIGHT_FAILED`, discarded, not
/// tried again by itself).
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_for_the_preflight_that_fails_installs_nothing_and_blames_no_package() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let ledger = stand.ledger().await;
    let good = good_preflight_stub(
        stand.dir.path(),
        prro::update::RUNNING_VERSION,
        &stand.dir.path().join("ran-from"),
    );
    let staged = stand.stage(&good, prro::update::RUNNING_VERSION, Urgency::Urgent);
    std::fs::create_dir_all(stand.layout.staging_dir.join("preflight-main.db")).unwrap();
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    nothing_changed(
        &stand,
        &outcome,
        "copying the backups for the pre-flight",
        &ledger,
    )
    .await;
    assert!(!stand.layout.incoming().exists());
    assert!(staged.package.exists(), "the package is kept");
    assert!(!stand.dir.path().join("ran-from").exists(), "nothing ran");
    assert!(!stand
        .audit_events()
        .await
        .iter()
        .any(|e| e == "UPDATE_PREFLIGHT_FAILED"));
}

/// The staged package changed since it was verified (its hash re-checked at the install): not
/// installed, nothing backed up, nothing changed; the changed package is discarded.
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_package_that_changed_installs_nothing() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let ledger = stand.ledger().await;
    let good = good_preflight_stub(
        stand.dir.path(),
        prro::update::RUNNING_VERSION,
        &stand.dir.path().join("ran-from"),
    );
    let staged = stand.stage(&good, prro::update::RUNNING_VERSION, Urgency::Urgent);
    change_last_byte(&staged.package);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    nothing_changed(
        &stand,
        &outcome,
        "the staged package changed since it was verified",
        &ledger,
    )
    .await;
    assert!(!stand.layout.incoming().exists());
    assert!(!staged.package.exists(), "the changed package is discarded");
    assert_eq!(files_in(&stand.layout.backups_dir()), Vec::<String>::new());
}

/// The new program placed beside the current one is not the package (its hash re-checked
/// there): the staged package is changed under the install, between its check and its copy —
/// while the install's audit row after the backup waits for the database's write lock, which
/// this test holds. Not installed, nothing changed, the placed file removed.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_program_that_is_not_the_package_once_placed_installs_nothing() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let ledger = stand.ledger().await;
    let good = good_preflight_stub(
        stand.dir.path(),
        prro::update::RUNNING_VERSION,
        &stand.dir.path().join("ran-from"),
    );
    let staged = stand.stage(&good, prro::update::RUNNING_VERSION, Urgency::Urgent);
    let pool = prro::db::open_pool_no_migrate(&stand.layout.db_path)
        .await
        .unwrap();
    let mut held = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let installing = tokio::spawn({
        let (layout, staged) = (stand.layout.clone(), staged.clone());
        let options = stand.options(Duration::from_secs(30), None);
        async move { apply::install(&layout, &staged, &options).await }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while stand.phase() != Some(Phase::BackedUp) {
        assert!(std::time::Instant::now() < deadline, "never backed up");
        assert!(
            !installing.is_finished(),
            "the install ended before its backup"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    change_last_byte(&staged.package);
    sqlx::query("ROLLBACK").execute(&mut *held).await.unwrap();
    drop(held);
    pool.close().await;
    let outcome = installing.await.unwrap();
    nothing_changed(
        &stand,
        &outcome,
        "the new program placed beside the current one is not the package",
        &ledger,
    )
    .await;
    assert!(
        !stand.layout.incoming().exists(),
        "the placed file is removed"
    );
    assert!(!stand.dir.path().join("ran-from").exists(), "nothing ran");
}

/// The new program cannot be placed beside the current one (here a folder in its place; a
/// full disk takes the same way — the free-space check counts the databases twice, not the
/// program's copy): not installed, nothing changed, the package kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_program_that_cannot_be_placed_installs_nothing() {
    let stand = Stand::new().await;
    stand.issue(&[SHIFT_OPEN, SELL]).await;
    let ledger = stand.ledger().await;
    let good = good_preflight_stub(
        stand.dir.path(),
        prro::update::RUNNING_VERSION,
        &stand.dir.path().join("ran-from"),
    );
    let staged = stand.stage(&good, prro::update::RUNNING_VERSION, Urgency::Urgent);
    std::fs::create_dir_all(stand.layout.incoming()).unwrap();
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    nothing_changed(
        &stand,
        &outcome,
        "placing the new program beside the current one",
        &ledger,
    )
    .await;
    assert!(staged.package.exists(), "the package is kept");
    assert!(!stand.dir.path().join("ran-from").exists(), "nothing ran");
}

// ─── review 2026-12-20: "exactly one more attempt" ─────────────────────────

/// The operator's one more attempt of a failed package, POSTPONED by the rules (a normal
/// release waits for the shift that opened meanwhile): the attempt was not made, so the package
/// stays remembered — before this fix the install forgot it as it began deciding, and the next
/// ordinary check took the package by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_the_rules_postpone_keeps_the_failed_package_remembered() {
    let stand = Stand::new().await;
    let version = prro::update::RUNNING_VERSION;
    let fails = stand.stub("fails", "exit 3");
    let staged = stand.stage(&fails, version, Urgency::Normal);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    assert!(
        matches!(&outcome, InstallOutcome::NotInstalled(r) if r.contains("pre-flight")),
        "{outcome:?}"
    );
    let remembered = state::load(&stand.layout.state_file())
        .unwrap()
        .unwrap()
        .failed_package
        .expect("remembered");
    stand.issue(&[SHIFT_OPEN]).await;
    let staged = stand.stage(&fails, version, Urgency::Normal);
    let outcome = apply::install(
        &stand.layout,
        &staged,
        &stand.options(Duration::from_secs(30), None),
    )
    .await;
    assert!(
        matches!(&outcome, InstallOutcome::NotInstalled(r) if r.contains("shift")),
        "{outcome:?}"
    );
    let st = state::load(&stand.layout.state_file()).unwrap().unwrap();
    assert_eq!(st.phase, Phase::NotInstalled);
    assert_eq!(
        st.failed_package,
        Some(remembered),
        "kept: no attempt was made"
    );
}

/// The memory of a failed package is cleared exactly when the retried install begins
/// replacing the program: not after its pre-flight passed, nor at a start after that; at the
/// swap. (Here the swap is cut short; the start finds the old program in place — not
/// installed — and nothing is remembered any more: the attempt was made.)
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_forgets_the_failed_package_only_as_it_begins_replacing_the_program() {
    let stand = Stand::new().await;
    let version = prro::update::RUNNING_VERSION;
    let broken = stand.dir.path().join("preflight-fails");
    std::fs::write(&broken, b"").unwrap();
    let flaky = stand.stub(
        "flaky",
        &format!(
            "if [ -f '{}' ]; then exit 3; fi\necho 'PRRO_UPDATE_PREFLIGHT {{\"contract\":1,\
             \"ok\":true,\"version\":\"{version}\",\"stage\":\"done\",\"error\":null,\
             \"main_schema\":1,\"secure_schema\":1}}'",
            broken.display()
        ),
    );
    let failed_package = || {
        state::load(&stand.layout.state_file())
            .unwrap()
            .unwrap()
            .failed_package
    };
    let install = |step: Option<Step>| {
        let staged = stand.stage(&flaky, version, Urgency::Urgent);
        let options = stand.options(Duration::from_secs(30), step);
        let layout = stand.layout.clone();
        async move { apply::install(&layout, &staged, &options).await }
    };
    assert!(matches!(
        install(None).await,
        InstallOutcome::NotInstalled(_)
    ));
    let remembered = failed_package().expect("remembered");
    // What made it fail is gone; the operator asks for one more attempt.
    std::fs::remove_file(&broken).unwrap();
    assert_eq!(
        install(Some(Step::PreflightPassed)).await,
        InstallOutcome::Interrupted(Step::PreflightPassed)
    );
    assert_eq!(failed_package(), Some(remembered.clone()), "pre-flighted");
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
    assert_eq!(failed_package(), Some(remembered), "and after a start");
    assert_eq!(
        install(Some(Step::MovedCurrent)).await,
        InstallOutcome::Interrupted(Step::MovedCurrent)
    );
    assert_eq!(stand.phase(), Some(Phase::Swapping));
    assert_eq!(failed_package(), None, "the program began to be replaced");
    assert_eq!(start(&stand).await, Ok(StartAction::Proceed));
    assert_eq!(stand.phase(), Some(Phase::NotInstalled));
    assert_eq!(failed_package(), None);
    assert_eq!(stand.exe_bytes(), OLD_PROGRAM);
}
