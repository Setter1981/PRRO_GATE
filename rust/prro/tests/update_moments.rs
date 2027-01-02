//! WHEN a release installs (self-update slice G, part 2), driven through the real service:
//!
//! * a shift closed through the production write path (a Z) makes the update loop look at the
//!   staged normal release AT ONCE ("the ledger became quiet") and ask for its install — not
//!   after the check interval;
//! * a release staged before the start (its package and signed files on disk) is verified again
//!   and installed by the start BEFORE anything is served — the cash-register program never got
//!   a real answer from the old program; with a shift open, remembered as rolled back, "only by
//!   the button", or one signature only, the start serves and installs nothing.
//!
//! Unix only (a shell-script package).

#![cfg(unix)]

mod common;

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::update::apply::{Layout, Staged};
use prro::update::controller::UpdateController;
use prro::update::manifest::{Release, TrustRoot, Urgency, Version};
use prro::update::second_signature::SecondSignature;
use prro::update::serve::{AfterServe, ServeOptions};
use prro::update::state::{self, Phase};

const FN: &str = "4000000001";
const CASHIER: &str = "moment-cashier";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
const OLD_PROGRAM: &[u8] = b"#!/bin/sh\n# the old program\nexit 0\n";

fn v(s: &str) -> Version {
    s.parse().unwrap()
}

// ─── the tax service and the keys ──────────────────────────────────────────

#[derive(Default)]
struct AcceptAll {
    seq: AtomicUsize,
    last_sfn: Mutex<String>,
}

#[async_trait]
impl DpsChannel for AcceptAll {
    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let sfn = format!("MOMENT-SFN-{}", self.seq.fetch_add(1, Ordering::SeqCst));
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

fn free_loopback_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket.set_reuseaddr(true).expect("SO_REUSEADDR");
    socket
        .bind("127.0.0.1:0".parse().expect("addr"))
        .expect("bind ephemeral port");
    let port = socket.local_addr().expect("local_addr").port();
    std::mem::forget(socket);
    port
}

fn write_exe(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Stand {
    dir: tempfile::TempDir,
    config: PathBuf,
    cfg: AppConfig,
    exe: PathBuf,
    port: u16,
}

impl Stand {
    /// One provisioned register with a cashier and its listener, the supervisor on, `[updates]`
    /// as given; the current program a do-nothing script.
    async fn new(updates: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("var");
        std::fs::create_dir_all(&data).unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("prro");
        write_exe(&exe, OLD_PROGRAM);
        let port = free_loopback_port();
        let config = dir.path().join("prro.toml");
        // Nothing listens at the address, the documents go to the test's own tax service: the
        // automatic offline entry and the automatic code request stay off.
        std::fs::write(
            &config,
            format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
                 secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n\n\
                 [supervisor]\nenabled = true\n\n[supervisor.dps]\nendpoint = \"http://127.0.0.1:9\"\n\n\
                 [offline]\nauto_enter_on_unreachable = false\nauto_replenish_codes = false\n\n\
                 [[listeners]]\ntype = \"rest_http\"\nport = {port}\ndriver_id = \"drv-moment\"\n\
                 fn = \"{FN}\"\nlisten_addr = \"127.0.0.1\"\n\n{updates}",
                data.join("main.db").display(),
                data.join("secure.db").display(),
            ),
        )
        .unwrap();
        let cfg = AppConfig::from_toml(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let app = App::boot(cfg.clone()).await.expect("boot");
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
                key_path: "/nonexistent/moment.dat".into(),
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
        app.db().close().await;
        app.db_secure().close().await;
        drop(app);
        Self {
            dir,
            config,
            cfg,
            exe,
            port,
        }
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }

    fn layout(&self) -> Layout {
        Layout::for_program(&self.cfg, self.exe.clone())
    }

    async fn exec(&self, sql: &str) {
        let pool = prro::db::open_pool_no_migrate(&self.cfg.database.db_path)
            .await
            .unwrap();
        sqlx::query(sql).execute(&pool).await.unwrap();
        pool.close().await;
    }
}

/// One exchange: the status code and the body; `None` — nothing accepted the connection.
async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
) -> Option<(u16, serde_json::Value)> {
    let mut s = tokio::net::TcpStream::connect(addr).await.ok()?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.ok()?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.ok()?;
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n")?;
    let status: u16 = head.split(' ').nth(1)?.parse().ok()?;
    Some((
        status,
        serde_json::from_str(rest).unwrap_or(serde_json::Value::Null),
    ))
}

fn command(command_type: &str, key: &str) -> String {
    format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}",
            "idempotency_key":"{key}","cashier_id":"{CASHIER}","department":null,
            "return_check_number":null,
            "payload":{{"direction":"SALE","totals":{{"sale_kopecks":0,"return_kopecks":0}}}}}}"#
    )
}

async fn wait_for_status(addr: SocketAddr, wanted: u16) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some((status, _)) = http(addr, "GET", &format!("/v1/status/{FN}"), "").await {
            if status == wanted {
                return;
            }
        }
        assert!(std::time::Instant::now() < deadline, "never {wanted}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ─── a shift closed: the loop looks at once ───────────────────────────────

/// The production write path closes the shift (an online Z): the update loop — its interval a
/// day, its source unreachable — asks for the install of the staged normal release within
/// moments of the Z's answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_z_closing_the_shift_makes_the_loop_install_at_once() {
    let stand = Stand::new("").await;
    let app = App::boot(stand.cfg.clone()).await.expect("boot");
    let registry = Arc::new(
        BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            Arc::new(AcceptAll::default()) as Arc<dyn DpsChannel>,
            &FixtureLoader,
        )
        .await
        .unwrap(),
    );
    let controller = UpdateController::new(
        prro::config::UpdatesCfg {
            enabled: true,
            // Never answers: a check fails at once, locally.
            manifest_url: Some("http://127.0.0.1:9/rel/manifest.json".into()),
            check_interval_secs: 86_400,
            ..prro::config::UpdatesCfg::default()
        },
        stand.layout(),
        prro::update::Trust::production(),
        stand.config.clone(),
    );
    controller.set_staged(Some(Staged {
        release: Release {
            version: v("9.0.0"),
            urgency: Urgency::Normal,
            package_url: "p".into(),
            package_size: 1,
            package_sha256: [0; 32],
            min_from_version: None,
            issued_at: "2026-12-11T00:00:00Z".into(),
            notes: String::new(),
            target: prro::update::BUILD_TARGET.into(),
        },
        package: "/nonexistent".into(),
        second_signature: SecondSignature::Enough { keys: 2, needed: 2 },
    }));
    app.attach_updates(Arc::clone(&controller));
    // No check is asked for: the loop's own first look is 30 s away, its interval a day — only
    // the shift's close can make it look within the test.
    let asked = Arc::clone(&controller);
    let server = prro::runtime::supervisor::run_with_registry(app, registry, async move {
        asked.install_requested().await;
    });
    let client = async {
        wait_for_status(stand.addr(), 200).await;
        let (status, body) = http(
            stand.addr(),
            "POST",
            "/v1/ingress/webcheck",
            &command("SHIFT_OPEN", "open-1"),
        )
        .await
        .unwrap();
        assert_eq!(status, 200, "{body}");
        // A shift opened is no moment: nothing was asked for.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            controller.status().last_check.is_none(),
            "{:?}",
            controller.status()
        );
        let (status, body) = http(
            stand.addr(),
            "POST",
            "/v1/ingress/webcheck",
            &command("Z_REPORT", "z-1"),
        )
        .await
        .unwrap();
        assert_eq!(status, 200, "{body}");
        std::time::Instant::now()
    };
    let (stopped, closed_at) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(server, client)
    })
    .await
    .expect("the install was asked for: the service stopped");
    assert!(stopped.is_ok(), "{stopped:?}");
    assert!(
        closed_at.elapsed() < Duration::from_secs(10),
        "asked within moments of the Z, not after the day-long interval"
    );
    let staged = controller.take_install_request().expect("the install");
    assert_eq!(staged.release.version.to_string(), "9.0.0");
}

// ─── a release staged before the start ─────────────────────────────────────

/// A shell script that answers the pre-flight as a good new program of `version` would.
fn good_preflight_stub(dir: &Path, version: &str) -> PathBuf {
    let p = dir.join("good-new-program");
    write_exe(
        &p,
        format!(
            "#!/bin/sh\necho 'PRRO_UPDATE_PREFLIGHT {{\"contract\":1,\"ok\":true,\
             \"version\":\"{version}\",\"stage\":\"done\",\"error\":null,\"main_schema\":1,\
             \"secure_schema\":1}}'\n"
        )
        .as_bytes(),
    );
    p
}

/// What a check leaves on disk for release 0.9.0 (normal) of `package`: the package in the
/// staging folder and its signed files beside it (`.sig2` only when `countersigned`). The trust
/// of the program that starts over it.
fn staged_on_disk(stand: &Stand, package: &Path, countersigned: bool) -> prro::update::Trust {
    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    let (second, second_public) = prro::update::manifest::generate_key_pair().unwrap();
    let manifest = prro::update::manifest::manifest_for_package(
        package,
        &prro::update::manifest::ReleaseFacts {
            version: v("0.9.0"),
            urgency: Urgency::Normal,
            package_url: "pkg".into(),
            target: prro::update::BUILD_TARGET.into(),
            min_from_version: None,
            notes: String::new(),
            issued_at: chrono::Utc::now().to_rfc3339(),
        },
    )
    .unwrap();
    let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let sig = prro::update::manifest::sign_manifest(&pkcs8, &bytes).unwrap();
    let sig2 = if countersigned {
        prro::update::manifest::sign_manifest(&second, &bytes).unwrap()
    } else {
        String::new()
    };
    let staging = stand.layout().staging_dir;
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::copy(package, staging.join("prro-0.9.0.pkg")).unwrap();
    prro::update::staged_release::store(
        &prro::update::staged_release::dir_in(&staging),
        &bytes,
        &sig,
        sig2.as_bytes(),
    )
    .unwrap();
    prro::update::Trust::for_test(vec![public], v("0.0.1"), prro::update::BUILD_TARGET)
        .with_root(TrustRoot::rehearsal(vec![public, second_public]))
}

const UPDATES: &str = "[updates]\nenabled = true\n\
     manifest_url = \"http://127.0.0.1:9/rel/manifest.json\"\nrestart = \"exit\"\n";

/// Start the service over the stand with `trust`; return how it ended and every answer the
/// status route gave meanwhile (polled from the start; `None` — nothing accepted).
async fn start_and_watch(
    stand: &Stand,
    trust: prro::update::Trust,
    stop_once_served: bool,
) -> (AfterServe, Vec<Option<(u16, String)>>) {
    let options = ServeOptions {
        exe: stand.exe.clone(),
        trust,
        start_lock_wait: Duration::from_secs(5),
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let config = stand.config.clone();
    let serving = tokio::spawn(async move {
        prro::update::serve::serve_gateway(
            &config,
            async {
                let _ = stop_rx.await;
            },
            options,
        )
        .await
    });
    let mut seen = Vec::new();
    let mut stop_tx = Some(stop_tx);
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    while !serving.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "the start never ended: {seen:?}"
        );
        let answer = http(stand.addr(), "GET", &format!("/v1/status/{FN}"), "")
            .await
            .map(|(status, body)| {
                (
                    status,
                    body["error_code"].as_str().unwrap_or_default().to_string(),
                )
            });
        if stop_once_served && answer.as_ref().is_some_and(|(s, _)| *s == 200) {
            if let Some(stop) = stop_tx.take() {
                let _ = stop.send(());
            }
        }
        seen.push(answer);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let ended = serving.await.unwrap().expect("the service ends cleanly");
    (ended, seen)
}

/// A release staged before the start, no shift open: installed by the start before anything is
/// served — the status route never answered for real; the new program is in place awaiting
/// its confirmation.
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_release_is_installed_at_the_start_before_the_first_request_is_served() {
    let stand = Stand::new(UPDATES).await;
    let package = good_preflight_stub(stand.dir.path(), "0.9.0");
    let trust = staged_on_disk(&stand, &package, true);
    let (ended, seen) = start_and_watch(&stand, trust, false).await;
    assert_eq!(
        ended,
        AfterServe::HandOver {
            mode: prro::config::RestartMode::Exit,
            program: stand.exe.clone()
        }
    );
    assert_eq!(
        std::fs::read(&stand.exe).unwrap(),
        std::fs::read(&package).unwrap(),
        "the new program is in place"
    );
    let state = state::load(&stand.layout().state_file()).unwrap().unwrap();
    assert_eq!(state.phase, Phase::AwaitingConfirmation);
    assert_eq!(state.to_version, "0.9.0");
    assert!(
        seen.iter().flatten().all(|(status, code)| *status == 503
            && (code == "GATEWAY_STARTING" || code == "GATEWAY_UPDATING")),
        "never a real answer before the install: {seen:?}"
    );
    // The old program never began a serving run — no loop, no front filled: its run marker
    // (written where the serving run begins) is not there.
    let pool = prro::db::open_pool_no_migrate(&stand.cfg.database.db_path)
        .await
        .unwrap();
    let starts = prro::problems::store::meta_get(&pool, prro::problems::journal::META_STARTS)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(starts, None, "the old program began to serve");
}

/// The start serves and installs nothing — the old program stays — when a shift is open, the
/// package is remembered as rolled back, "only by the button" is on, or the release has one
/// signature only.
#[tokio::test(flavor = "multi_thread")]
async fn the_start_serves_and_installs_nothing_when_the_rules_or_the_checks_say_no() {
    for case in [
        "shift open",
        "rolled back",
        "only by the button",
        "one signature",
    ] {
        let stand = Stand::new(UPDATES).await;
        let package = good_preflight_stub(stand.dir.path(), "0.9.0");
        let trust = staged_on_disk(&stand, &package, case != "one signature");
        match case {
            "shift open" => {
                stand
                    .exec(
                        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, \
                         cash_balance_kop, opened_by_cashier_id) \
                         VALUES (x'07070707070707070707070707070707', '4000000001', 'OPENED', \
                         'ONLINE', 0, 'c')",
                    )
                    .await;
                stand
                    .exec(
                        "UPDATE node_state SET shift_state = 'OPENED', \
                         current_shift_id = x'07070707070707070707070707070707' \
                         WHERE fiscal_number = '4000000001'",
                    )
                    .await
            }
            "rolled back" => {
                let hash = prro::update::manifest::to_hex(
                    &prro::update::manifest::sha256_file(&package).unwrap(),
                );
                state::store(
                    &stand.layout().state_file(),
                    &state::UpdateState {
                        schema_version: state::STATE_SCHEMA_VERSION,
                        phase: Phase::RolledBack,
                        from_version: "0.0.1".into(),
                        to_version: "0.9.0".into(),
                        urgency: "normal".into(),
                        package: None,
                        package_sha256: Some(hash.clone()),
                        issued_at: None,
                        backup_main: None,
                        backup_secure: None,
                        db_path: stand.cfg.database.db_path.clone(),
                        secure_db_path: stand.cfg.database.secure_db_path.clone(),
                        attempts: 4,
                        db_restored: true,
                        last_result: Some("rolled back".into()),
                        updated_at: String::new(),
                        failed_package: Some(state::FailedPackage {
                            package_sha256: hash,
                            version: "0.9.0".into(),
                            why: state::failure::ROLLED_BACK.into(),
                            detail: "did not come up".into(),
                            at: "2026-12-19T10:00:00+00:00".into(),
                        }),
                        rollback_retries: None,
                    },
                )
                .unwrap();
            }
            "only by the button" => stand
                .exec("INSERT INTO gateway_meta (key, value) VALUES ('update.auto_install', 'off')")
                .await,
            _ => {}
        }
        let (ended, seen) = start_and_watch(&stand, trust, true).await;
        assert_eq!(ended, AfterServe::Stopped, "{case}");
        assert!(
            seen.iter().flatten().any(|(status, _)| *status == 200),
            "{case}: it served"
        );
        assert_eq!(
            std::fs::read(&stand.exe).unwrap(),
            OLD_PROGRAM,
            "{case}: nothing installed"
        );
        let phase = state::load(&stand.layout().state_file())
            .unwrap()
            .map(|s| s.phase);
        let expected = (case == "rolled back").then_some(Phase::RolledBack);
        assert_eq!(phase, expected, "{case}: no install began");
    }
}
