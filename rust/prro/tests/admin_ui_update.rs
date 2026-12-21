//! Self-update U1 — the update block of the admin page's "Шлюз" page and its "install now"
//! button (`POST /shliuz/onovlennia`), pinned at the HTTP level: what the block shows for each
//! state (the running version, the staged version and its urgency, the state file's phase and
//! result, the last check); that the install needs a session AND the form's CSRF token — an
//! unauthenticated or forged POST changes nothing and never reaches the controller; that the
//! button asks the service's own controller, through the same decision as
//! `prro admin update install` (never over a document in flight, a normal release never over
//! an open shift — nothing forces it); and that what the block shows is escaped and carries no
//! secret. Mutation-gate teeth for #486.

mod admin_ui_common;
mod admin_ui_write_common;

use std::sync::Arc;

use admin_ui_common::{get, post, send, visible_text, Resp, BOUND};
use admin_ui_write_common::{config_toml, ok_page, sign_in, NoNetwork};
use axum::http::StatusCode;
use prro::admin_ui::{self, html::esc, AdminSettings, AdminUiState};
use prro::config::{AppConfig, UpdatesCfg};
use prro::db::{open_pool, open_secure_pool};
use prro::services::time_budget::SystemClock;
use prro::update::apply::{Layout, Staged};
use prro::update::auto_install::AutoInstall;
use prro::update::controller::{answer, QuietProbe, UpdateController, UpdateRequest};
use prro::update::decision::{decide, Decision, Snapshot};
use prro::update::manifest::TrustRoot;
use prro::update::second_signature::SecondSignature;
use prro::update::state::{self, Phase, UpdateState, STATE_SCHEMA_VERSION};
use prro::update::{Release, Trust, Urgency, Version, RUNNING_VERSION};
use sqlx::SqlitePool;
use wiremock::ResponseTemplate;

const INSTALL: &str = "/shliuz/onovlennia";
const INSTALL_FORM: &str = "action=\"/shliuz/onovlennia\"";
const BLOCK: &str = "Оновлення програми";
/// A secret written into the update source's address; it must never reach the page.
const SOURCE_SECRET: &str = "UPDSECRET77";

/// What the running service's probe would say, fixed by the test.
struct Fixed(Snapshot);

#[async_trait::async_trait]
impl QuietProbe for Fixed {
    async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        Ok(self.0.clone())
    }
}

struct Stand {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    router: axum::Router,
    updates: Arc<UpdateController>,
}

/// The admin page with settings over real migrated databases; its gateway page shows the
/// update block of `updates` when `with_updates`.
async fn stand(with_updates: bool, cfg_updates: UpdatesCfg) -> Stand {
    stand_with(with_updates, cfg_updates, Trust::production()).await
}

/// [`stand`] whose controller checks manifests against `trust`.
async fn stand_with(with_updates: bool, cfg_updates: UpdatesCfg, trust: Trust) -> Stand {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&config_toml(dir.path())).expect("config");
    let main = open_pool(&cfg.database.db_path).await.expect("main");
    let secure = open_secure_pool(&cfg.database.secure_db_path)
        .await
        .expect("secure");
    let updates = UpdateController::new(
        cfg_updates,
        Layout {
            exe: dir.path().join("prro"),
            staging_dir: dir.path().join("updates"),
            db_path: cfg.database.db_path.clone(),
            secure_db_path: cfg.database.secure_db_path.clone(),
        },
        trust,
        dir.path().join("prro.toml"),
    );
    let settings = AdminSettings {
        keys_dir: admin_ui::keys_dir_for(&cfg),
        config: cfg,
        loader: Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        provider: Arc::new(NoNetwork),
    };
    let state = AdminUiState::with_clock(
        main.clone(),
        secure,
        None,
        BOUND.parse().unwrap(),
        Arc::new(SystemClock),
        10,
    )
    .with_settings(settings)
    .with_updates(with_updates.then(|| Arc::clone(&updates)));
    Stand {
        _dir: dir,
        main,
        router: admin_ui::router(state),
        updates,
    }
}

fn staged(urgency: Urgency) -> Staged {
    Staged {
        release: Release {
            version: Version {
                major: 9,
                minor: 4,
                patch: 2,
            },
            urgency,
            package_url: "prro-9.4.2.exe".into(),
            package_size: 1,
            package_sha256: [0; 32],
            min_from_version: None,
            issued_at: "2026-12-11T18:00:00Z".into(),
            notes: String::new(),
            target: "t".into(),
        },
        package: "/nonexistent/prro-9.4.2.pkg".into(),
        second_signature: SecondSignature::Enough { keys: 2, needed: 2 },
    }
}

fn state_file(updates: &UpdateController, phase: Phase, last_result: &str) {
    state::store(
        &updates.layout().state_file(),
        &UpdateState {
            schema_version: STATE_SCHEMA_VERSION,
            phase,
            from_version: "0.1.0".into(),
            to_version: "9.4.1".into(),
            urgency: "urgent".into(),
            package: None,
            package_sha256: None,
            issued_at: None,
            backup_main: None,
            backup_secure: None,
            db_path: "m.db".into(),
            secure_db_path: "s.db".into(),
            attempts: 1,
            db_restored: false,
            last_result: Some(last_result.into()),
            updated_at: String::new(),
            failed_package: None,
            rollback_retries: None,
        },
    )
    .unwrap();
}

/// What a person reads on the page: the visible text, whitespace collapsed.
fn seen(r: &Resp) -> String {
    visible_text(&r.body)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `ok` of every "update install" audit row the admin page wrote, oldest first.
async fn page_installs(main: &SqlitePool) -> Vec<bool> {
    let payloads: Vec<String> = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE entity_type = 'update' \
         AND event_type = ? ORDER BY audit_id",
    )
    .bind(prro::operator_actions::OPERATOR_ACTION_EVENT)
    .fetch_all(main)
    .await
    .unwrap();
    payloads
        .iter()
        .map(|p| serde_json::from_str::<serde_json::Value>(p).unwrap())
        .filter(|p| p["via"] == "admin_ui")
        .map(|p| {
            assert_eq!(p["command"], "update install", "{p}");
            p["ok"].as_bool().expect("ok")
        })
        .collect()
}

/// Each row of the block, as it reads, for a service that never updated, then with a
/// release staged, a state file and a check behind it. The button is there only when a
/// release is staged, and it carries the session's form token.
#[tokio::test]
async fn the_update_block_shows_what_the_controller_knows() {
    let st = stand(true, UpdatesCfg::default()).await;
    let (cookie, csrf) = sign_in(&st.router).await;

    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r);
    for shown in [
        BLOCK.to_string(),
        format!("Працює версія {RUNNING_VERSION}"),
        "Оновлення увімкнені ні".into(),
        "Ключ випуску вбудовано так".into(),
        "Завантажена версія —".into(),
        "Стан останнього оновлення —".into(),
        "Чим завершилось —".into(),
        "Остання перевірка —".into(),
        "Результат перевірки —".into(),
    ] {
        assert!(text.contains(&shown), "{shown:?} not shown: {text}");
    }
    assert!(
        !r.body.contains(INSTALL_FORM),
        "nothing staged: nothing to install"
    );

    // A check (updates are off: it says so), a staged urgent release, a state file.
    assert!(st.updates.check().await.is_err());
    st.updates.set_staged(Some(staged(Urgency::Urgent)));
    state_file(
        &st.updates,
        Phase::NotInstalled,
        "the new program failed its pre-flight",
    );
    let last_check = st.updates.status().last_check.expect("checked");
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r);
    for shown in [
        "Завантажена версія 9.4.2 (urgent)".to_string(),
        "Стан останнього оновлення not_installed".into(),
        "Чим завершилось the new program failed its pre-flight".into(),
        format!("Остання перевірка {last_check}"),
        "Результат перевірки updates are disabled".into(),
    ] {
        assert!(text.contains(&shown), "{shown:?} not shown: {text}");
    }
    assert!(r.body.contains(INSTALL_FORM), "{}", r.body);
    assert!(
        r.body
            .contains(&format!("name=\"csrf\" value=\"{}\"", esc(&csrf))),
        "the button carries the session's form token"
    );

    st.updates.set_staged(Some(staged(Urgency::Normal)));
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    let text = seen(&r);
    assert!(text.contains("Завантажена версія 9.4.2 (normal)"), "{text}");
}

/// A service without its update controller shows no update block, and its install route
/// is not there.
#[tokio::test]
async fn without_the_controller_there_is_no_update_block_and_no_install() {
    let st = stand(false, UpdatesCfg::default()).await;
    st.updates.set_staged(Some(staged(Urgency::Urgent)));
    st.updates
        .attach(Arc::new(Fixed(Snapshot::default())), st.main.clone());
    let (cookie, csrf) = sign_in(&st.router).await;
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    assert!(!r.body.contains(BLOCK), "{}", r.body);
    assert!(!r.body.contains(INSTALL_FORM));
    let r = send(
        &st.router,
        post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert!(st.updates.take_install_request().is_none());
    assert!(page_installs(&st.main).await.is_empty());
}

/// "Install now" needs a session AND the form's token: without either the POST changes
/// nothing — no install is asked for, no audit row — and only the signed-in form with its
/// token reaches the controller.
#[tokio::test]
async fn the_install_button_needs_a_session_and_the_forms_token() {
    let st = stand(true, UpdatesCfg::default()).await;
    st.updates.set_staged(Some(staged(Urgency::Urgent)));
    st.updates
        .attach(Arc::new(Fixed(Snapshot::default())), st.main.clone());
    let (cookie, csrf) = sign_in(&st.router).await;

    // Not signed in: to the sign-in page.
    let r = send(&st.router, post(INSTALL, None, &[("csrf", csrf.as_str())])).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), Some("/login"));
    // Signed in, but a forged token, or none.
    for form in [vec![("csrf", "forged-token")], vec![]] {
        let r = send(&st.router, post(INSTALL, Some(&cookie), &form)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{form:?}: {}", r.body);
        assert!(!seen(&r).contains("installing"), "{}", r.body);
    }
    assert!(
        st.updates.take_install_request().is_none(),
        "a refused POST asked for an install"
    );
    assert!(page_installs(&st.main).await.is_empty());

    // The signed-in form with its token: the controller is asked, and says what it does.
    let r = send(
        &st.router,
        post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    ok_page(&r);
    let text = seen(&r);
    assert!(
        text.contains("installing 9.4.2: the service stops taking requests"),
        "{text}"
    );
    assert!(text.contains(BLOCK), "{text}");
    let asked = st
        .updates
        .take_install_request()
        .expect("install asked for");
    assert_eq!(asked.release.version.to_string(), "9.4.2");
    assert_eq!(page_installs(&st.main).await, vec![true]);
}

/// The button asks the controller's `install` — the command line's — and so goes through
/// the same decision: refused while anything is in flight, a normal release refused over an
/// open shift, with the command line's own reason; nothing is asked for then. Installed only
/// when the decision allows it.
#[tokio::test]
async fn the_install_button_goes_through_the_same_decision_as_the_command_line() {
    let st = stand(true, UpdatesCfg::default()).await;
    let (cookie, csrf) = sign_in(&st.router).await;
    let open_shift = vec![("4000000001".to_string(), "OPENED".to_string())];
    let cases = [
        (
            Urgency::Urgent,
            Snapshot {
                documents_in_flight: 1,
                ..Snapshot::default()
            },
        ),
        (
            Urgency::Urgent,
            Snapshot {
                write_paths_running: 1,
                unclosed_shifts: open_shift.clone(),
                ..Snapshot::default()
            },
        ),
        (
            Urgency::Normal,
            Snapshot {
                unclosed_shifts: open_shift.clone(),
                ..Snapshot::default()
            },
        ),
        (
            Urgency::Urgent,
            Snapshot {
                unclosed_shifts: open_shift.clone(),
                ..Snapshot::default()
            },
        ),
        (Urgency::Normal, Snapshot::default()),
    ];
    let mut audited = Vec::new();
    for (urgency, snapshot) in cases {
        st.updates
            .attach(Arc::new(Fixed(snapshot.clone())), st.main.clone());
        st.updates.set_staged(Some(staged(urgency)));
        let decision = decide(urgency, &snapshot);
        if let Some(reason) = decision.reason() {
            // The command line's answer first: "not now", with the reason.
            let cli = answer(&st.updates, UpdateRequest::Install).await;
            assert_eq!(cli.exit_code, 75, "{cli:?}");
            assert_eq!(
                cli.stderr,
                vec![format!("prro admin update install: {reason}")]
            );
            let r = send(
                &st.router,
                post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
            )
            .await;
            ok_page(&r);
            assert!(
                r.body.contains(&esc(&reason)),
                "{urgency:?} {snapshot:?}: {reason:?} not shown: {}",
                r.body
            );
            assert!(!seen(&r).contains("installing"), "{}", r.body);
            assert!(
                st.updates.take_install_request().is_none(),
                "{urgency:?} {snapshot:?}: forced"
            );
            audited.push(false);
        } else {
            assert_eq!(decision, Decision::InstallNow);
            let r = send(
                &st.router,
                post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
            )
            .await;
            ok_page(&r);
            assert!(seen(&r).contains("installing 9.4.2"), "{}", r.body);
            assert!(
                st.updates.take_install_request().is_some(),
                "{urgency:?} {snapshot:?}: allowed, not asked for"
            );
            audited.push(true);
        }
    }
    assert_eq!(audited, vec![false, false, false, true, true]);
    assert_eq!(page_installs(&st.main).await, audited);
}

/// What the block shows is escaped (the state file is a file on disk; its text is not
/// trusted), and the update source's address — with whatever credentials were written into
/// it — is not on the page.
#[tokio::test]
async fn the_update_block_is_escaped_and_carries_no_secret() {
    let st = stand_with(
        true,
        UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!(
                "https://upd:{SOURCE_SECRET}@updates.example.invalid/rel/manifest.json"
            )),
            ..UpdatesCfg::default()
        },
        // A build without a release key (the production list holds one from 2026-12-16).
        Trust::for_test(vec![], "0.0.1".parse().unwrap(), "t"),
    )
    .await;
    // No release key in this controller's trust: the check refuses before any network.
    assert!(st.updates.check().await.is_err());
    state_file(
        &st.updates,
        Phase::NotInstalled,
        "<script>alert(1)</script>",
    );
    let (cookie, _) = sign_in(&st.router).await;
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    assert!(seen(&r).contains("Оновлення увімкнені так"), "{}", r.body);
    assert!(!r.body.contains("<script>alert(1)"), "{}", r.body);
    assert!(
        r.body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{}",
        r.body
    );
    assert!(!r.body.contains(SOURCE_SECRET), "{}", r.body);
}

/// Defence in depth: an update source with credentials (refused when the config is read;
/// built here directly) whose check really goes out and fails — the failure, with the
/// address it names, is on the page without the credentials.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_check_is_on_the_page_without_the_sources_credentials() {
    let (_, public) = prro::update::manifest::generate_key_pair().unwrap();
    let st = stand_with(
        true,
        UpdatesCfg {
            enabled: true,
            // Nothing listens on the discard port: the request fails at once, locally.
            manifest_url: Some(format!(
                "http://upd:{SOURCE_SECRET}@127.0.0.1:9/rel/manifest.json"
            )),
            ..UpdatesCfg::default()
        },
        Trust::for_test(vec![public], "0.0.1".parse().unwrap(), "t"),
    )
    .await;
    assert!(st.updates.check().await.is_err());
    let (cookie, _) = sign_in(&st.router).await;
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    assert!(
        seen(&r).contains("Результат перевірки http://127.0.0.1:9/rel/manifest.json"),
        "{}",
        r.body
    );
    assert!(!r.body.contains(SOURCE_SECRET), "{}", r.body);
}

const RETRY: &str = "/shliuz/onovlennia/povtor";
const RETRY_FORM: &str = "action=\"/shliuz/onovlennia/povtor\"";
const NOT_AGAIN: &str = "Сам не встановлюється знову";

/// The second and the third key of the rehearsal root [`rooted`] gives (the first is the test's
/// own release key, the old rule's one key): `publish` countersigns with the second.
fn root_key(n: usize) -> &'static (Vec<u8>, [u8; 32]) {
    static KEYS: std::sync::OnceLock<Vec<(Vec<u8>, [u8; 32])>> = std::sync::OnceLock::new();
    &KEYS.get_or_init(|| {
        (0..2)
            .map(|_| prro::update::manifest::generate_key_pair().unwrap())
            .collect()
    })[n]
}

/// A test trust: `public` is the old rule's one key; the rehearsal root is `public` and the two
/// [`root_key`]s, two needed.
fn rooted(public: [u8; 32]) -> Trust {
    Trust::for_test(vec![public], "0.0.1".parse().unwrap(), "t").with_root(TrustRoot::rehearsal(
        vec![public, root_key(0).1, root_key(1).1],
    ))
}

/// The bytes the source serves as the manifest of release 9.4.2 of the package `body`.
fn manifest_of(body: &[u8]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    std::fs::write(&pkg, body).unwrap();
    let manifest = prro::update::manifest::manifest_for_package(
        &pkg,
        &prro::update::manifest::ReleaseFacts {
            version: "9.4.2".parse().unwrap(),
            urgency: Urgency::Urgent,
            package_url: "pkg".into(),
            target: "t".into(),
            min_from_version: None,
            notes: String::new(),
            issued_at: "2026-12-11T18:00:00Z".into(),
        },
    )
    .unwrap();
    serde_json::to_vec(&manifest).unwrap()
}

/// `key`'s signature line over the manifest of `body`, as the source answers it.
fn line_by(key: &[u8], body: &[u8]) -> Option<ResponseTemplate> {
    let line = prro::update::manifest::sign_manifest(key, &manifest_of(body)).unwrap();
    Some(ResponseTemplate::new(200).set_body_string(line))
}

/// Release 9.4.2 of the package `body`, signed with `pkcs8`, countersigned with
/// `root_key(0)` (`.sig2`), served under `/rel/`.
async fn publish(server: &wiremock::MockServer, pkcs8: &[u8], body: &[u8]) {
    publish_with(server, pkcs8, body, line_by(&root_key(0).0, body)).await;
}

/// [`publish`] with `.sig2` answering `second` (`None`: not there — 404).
async fn publish_with(
    server: &wiremock::MockServer,
    pkcs8: &[u8],
    body: &[u8],
    second: Option<ResponseTemplate>,
) {
    use wiremock::matchers::{method, path};
    use wiremock::Mock;
    let bytes = manifest_of(body);
    let sig = prro::update::manifest::sign_manifest(pkcs8, &bytes).unwrap();
    for (p, b) in [
        ("/rel/manifest.json", bytes),
        ("/rel/manifest.json.sig", sig.into_bytes()),
        ("/rel/pkg", body.to_vec()),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b))
            .mount(server)
            .await;
    }
    if let Some(answer) = second {
        Mock::given(method("GET"))
            .and(path("/rel/manifest.json.sig2"))
            .respond_with(answer)
            .mount(server)
            .await;
    }
}

/// The state file after the package `body` of 9.4.2 failed its pre-flight. Its SHA-256 (hex).
fn state_file_failed(updates: &UpdateController, body: &[u8]) -> String {
    let hashed = updates.layout().staging_dir.with_file_name("hashed");
    std::fs::write(&hashed, body).unwrap();
    let hash =
        prro::update::manifest::to_hex(&prro::update::manifest::sha256_file(&hashed).unwrap());
    state::store(
        &updates.layout().state_file(),
        &UpdateState {
            schema_version: STATE_SCHEMA_VERSION,
            phase: Phase::NotInstalled,
            from_version: "0.1.0".into(),
            to_version: "9.4.2".into(),
            urgency: "urgent".into(),
            package: None,
            package_sha256: Some(hash.clone()),
            issued_at: Some("2026-12-11T18:00:00Z".into()),
            backup_main: None,
            backup_secure: None,
            db_path: "m.db".into(),
            secure_db_path: "s.db".into(),
            attempts: 0,
            db_restored: false,
            last_result: Some("the new program's pre-flight failed: exit 3".into()),
            updated_at: String::new(),
            failed_package: Some(state::FailedPackage {
                package_sha256: hash.clone(),
                version: "9.4.2".into(),
                why: state::failure::PREFLIGHT_FAILED.into(),
                detail: "the new program's pre-flight failed: exit 3".into(),
                at: "2026-12-19T10:00:00+00:00".into(),
            }),
            rollback_retries: None,
        },
    )
    .unwrap();
    hash
}

async fn package_requests(server: &wiremock::MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/rel/pkg")
        .count()
}

/// A release whose package failed: the block names it and offers «Спробувати ще раз» with
/// the form's token (no such button without one). The button needs a session and the token;
/// it asks the controller's `check --retry-failed` — the package the ordinary check refuses is
/// downloaded once more and staged — and is audited as that command.
#[tokio::test(flavor = "multi_thread")]
async fn the_retry_button_takes_a_failed_package_once_more() {
    let server = wiremock::MockServer::start().await;
    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    publish(&server, &pkcs8, b"package 9.4.2").await;
    let st = stand_with(
        true,
        UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
            ..UpdatesCfg::default()
        },
        rooted(public),
    )
    .await;
    let (cookie, csrf) = sign_in(&st.router).await;
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    assert!(!r.body.contains(RETRY_FORM), "no failed package: no retry");
    assert!(!seen(&r).contains(NOT_AGAIN), "{}", r.body);

    let hash = state_file_failed(&st.updates, b"package 9.4.2");
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r);
    assert!(
        text.contains(&format!(
            "{NOT_AGAIN} 9.4.2 (package SHA-256 {}…) failed its pre-flight",
            &hash[..12]
        )),
        "{text}"
    );
    assert!(r.body.contains(RETRY_FORM), "{}", r.body);
    assert!(
        r.body
            .contains(&format!("name=\"csrf\" value=\"{}\"", esc(&csrf))),
        "the button carries the session's form token"
    );
    // The ordinary check refuses it, downloading nothing.
    let refused = st.updates.check().await.unwrap_err();
    assert!(refused.contains("not tried again"), "{refused}");
    assert_eq!(package_requests(&server).await, 0);

    // Not signed in, a forged token, none: nothing is checked.
    let r = send(&st.router, post(RETRY, None, &[("csrf", csrf.as_str())])).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    for form in [vec![("csrf", "forged-token")], vec![]] {
        let r = send(&st.router, post(RETRY, Some(&cookie), &form)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{form:?}: {}", r.body);
    }
    assert_eq!(package_requests(&server).await, 0);
    assert!(st.updates.staged().is_none());

    // The signed-in button with its token: downloaded once more and staged.
    let r = send(
        &st.router,
        post(RETRY, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    ok_page(&r);
    let text = seen(&r);
    assert!(
        text.contains("9.4.2 (urgent) is downloaded, verified and staged"),
        "{text}"
    );
    assert_eq!(package_requests(&server).await, 1);
    assert_eq!(
        st.updates
            .staged()
            .expect("staged")
            .release
            .version
            .to_string(),
        "9.4.2"
    );
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE entity_type = 'update' \
         AND event_type = ? ORDER BY audit_id",
    )
    .bind(prro::operator_actions::OPERATOR_ACTION_EVENT)
    .fetch_all(&st.main)
    .await
    .unwrap();
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|p| serde_json::from_str(p).unwrap())
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["command"], "update check --retry-failed");
    assert_eq!(rows[0]["via"], "admin_ui");
    assert_eq!(rows[0]["ok"], true);
}

// ─── "only by the button" (`update::auto_install`): the switch in the block ───

const AUTO: &str = "/shliuz/onovlennia/avto";
const AUTO_FORM: &str = "action=\"/shliuz/onovlennia/avto\"";
const AUTO_ROW: &str = "Встановлювати оновлення самостійно";
const WAITS: &str = "Чекає на оператора";

/// The `UPDATE_AUTO_INSTALL_SET` rows: (actor, payload), oldest first.
async fn switch_rows(main: &SqlitePool) -> Vec<(Option<String>, serde_json::Value)> {
    let rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT actor, event_payload_json FROM audit_log WHERE entity_type = 'update' \
         AND event_type = ? ORDER BY audit_id",
    )
    .bind(prro::update::events::AUTO_INSTALL_SET)
    .fetch_all(main)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(a, p)| (a, serde_json::from_str(&p).unwrap()))
        .collect()
}

async fn switch_now(main: &SqlitePool) -> AutoInstall {
    prro::update::auto_install::mode(main).await.unwrap()
}

/// The block names the mode and offers the switch with the session's form token. The switch
/// (signed in, with the token) bans the loop's install — the command line's own
/// `auto_install::set`, audited with the page's entrance; the same position again says so and
/// writes no row; with a release staged the block says it waits for the operator; switched back
/// it is automatic again. A form that names no position changes nothing.
#[tokio::test]
async fn the_auto_install_switch_shows_and_moves_the_mode() {
    let st = stand(true, UpdatesCfg::default()).await;
    let (cookie, csrf) = sign_in(&st.router).await;
    let token = format!("name=\"csrf\" value=\"{}\"", esc(&csrf));

    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r);
    assert!(
        text.contains(&format!("{AUTO_ROW} так — коли правила дозволяють")),
        "{text}"
    );
    assert!(!text.contains(WAITS), "{text}");
    assert!(r.body.contains(AUTO_FORM), "{}", r.body);
    assert!(r.body.contains("name=\"auto\" value=\"off\""), "{}", r.body);
    assert!(r.body.contains(&token), "the switch carries the form token");
    assert!(
        text.contains("Встановлювати лише за командою оператора"),
        "{text}"
    );

    // Off: saved, shown, audited once with the page's entrance.
    let r = send(
        &st.router,
        post(
            AUTO,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("auto", "off")],
        ),
    )
    .await;
    ok_page(&r);
    let text = seen(&r);
    assert!(
        text.contains("Збережено: оновлення встановлюються лише за командою оператора"),
        "{text}"
    );
    assert!(
        text.contains(&format!("{AUTO_ROW} ні — лише за командою оператора")),
        "{text}"
    );
    assert_eq!(switch_now(&st.main).await, AutoInstall::OnRequest);
    let rows = switch_rows(&st.main).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0.as_deref(), Some("admin_ui"));
    assert_eq!(
        rows[0].1,
        serde_json::json!({ "from": "on", "to": "off", "via": "admin_ui" })
    );

    // The same again: says so, no second row.
    let r = send(
        &st.router,
        post(
            AUTO,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("auto", "off")],
        ),
    )
    .await;
    ok_page(&r);
    assert!(
        seen(&r).contains("Без змін: перемикач уже в цьому положенні."),
        "{}",
        r.body
    );
    assert_eq!(switch_rows(&st.main).await.len(), 1);

    // A release staged: it waits for the operator; the switch now offers "on".
    st.updates.set_staged(Some(staged(Urgency::Urgent)));
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r);
    assert!(
        text.contains(&format!(
            "{WAITS} 9.4.2 (urgent) — шлюз сам її не встановить"
        )),
        "{text}"
    );
    assert!(r.body.contains(INSTALL_FORM), "the button is still there");
    assert!(r.body.contains("name=\"auto\" value=\"on\""), "{}", r.body);
    assert!(
        text.contains("Дозволити шлюзу встановлювати самостійно"),
        "{text}"
    );

    // A form without a position: nothing moves.
    for bad in [
        vec![("csrf", csrf.as_str())],
        vec![("csrf", csrf.as_str()), ("auto", "1")],
    ] {
        let r = send(&st.router, post(AUTO, Some(&cookie), &bad)).await;
        ok_page(&r);
        assert!(seen(&r).contains("Не збережено"), "{bad:?}: {}", r.body);
    }
    assert_eq!(switch_now(&st.main).await, AutoInstall::OnRequest);
    assert_eq!(switch_rows(&st.main).await.len(), 1);

    // Back on: automatic, nothing shown as waiting.
    let r = send(
        &st.router,
        post(
            AUTO,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("auto", "on")],
        ),
    )
    .await;
    ok_page(&r);
    let text = seen(&r);
    assert!(
        text.contains("Збережено: шлюз сам встановлює оновлення, коли правила дозволяють."),
        "{text}"
    );
    assert!(!text.contains(WAITS), "{text}");
    assert_eq!(switch_now(&st.main).await, AutoInstall::Automatic);
    let rows = switch_rows(&st.main).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(
        rows[1].1,
        serde_json::json!({ "from": "off", "to": "on", "via": "admin_ui" })
    );
}

/// The switch needs a session AND the form's token: without either nothing moves and no row is
/// written; a service without its update controller has no switch at all.
#[tokio::test]
async fn the_auto_install_switch_needs_a_session_and_the_forms_token() {
    let st = stand(true, UpdatesCfg::default()).await;
    let (cookie, csrf) = sign_in(&st.router).await;
    let r = send(
        &st.router,
        post(AUTO, None, &[("csrf", csrf.as_str()), ("auto", "off")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), Some("/login"));
    for form in [
        vec![("csrf", "forged-token"), ("auto", "off")],
        vec![("auto", "off")],
    ] {
        let r = send(&st.router, post(AUTO, Some(&cookie), &form)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{form:?}: {}", r.body);
    }
    assert_eq!(switch_now(&st.main).await, AutoInstall::Automatic);
    assert!(switch_rows(&st.main).await.is_empty());
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM gateway_meta WHERE key = ?")
        .bind(prro::update::auto_install::META_KEY)
        .fetch_optional(&st.main)
        .await
        .unwrap();
    assert_eq!(stored, None);

    let without = stand(false, UpdatesCfg::default()).await;
    let (cookie, csrf) = sign_in(&without.router).await;
    let r = send(&without.router, get("/shliuz", Some(&cookie))).await;
    assert!(!r.body.contains(AUTO_FORM), "{}", r.body);
    let r = send(
        &without.router,
        post(
            AUTO,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("auto", "off")],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert_eq!(switch_now(&without.main).await, AutoInstall::Automatic);
}

/// With the ban on, "install now" is the operator's request: it installs where the rules allow
/// and is refused, with the command line's reason, where they refuse.
#[tokio::test]
async fn with_the_ban_on_the_install_button_keeps_its_rules() {
    let st = stand(true, UpdatesCfg::default()).await;
    let (cookie, csrf) = sign_in(&st.router).await;
    let r = send(
        &st.router,
        post(
            AUTO,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("auto", "off")],
        ),
    )
    .await;
    ok_page(&r);
    assert_eq!(switch_now(&st.main).await, AutoInstall::OnRequest);

    let open_shift = Snapshot {
        unclosed_shifts: vec![("4000000001".to_string(), "OPENED".to_string())],
        ..Snapshot::default()
    };
    st.updates
        .attach(Arc::new(Fixed(open_shift.clone())), st.main.clone());
    st.updates.set_staged(Some(staged(Urgency::Normal)));
    let reason = decide(Urgency::Normal, &open_shift)
        .reason()
        .expect("a normal release waits for the shift");
    let r = send(
        &st.router,
        post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    ok_page(&r);
    assert!(r.body.contains(&esc(&reason)), "{}", r.body);
    assert!(st.updates.take_install_request().is_none());

    st.updates
        .attach(Arc::new(Fixed(Snapshot::default())), st.main.clone());
    st.updates.set_staged(Some(staged(Urgency::Normal)));
    let r = send(
        &st.router,
        post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    ok_page(&r);
    assert!(seen(&r).contains("installing 9.4.2"), "{}", r.body);
    assert!(st.updates.take_install_request().is_some());
    assert_eq!(page_installs(&st.main).await, vec![false, true]);
    // The ban is still on.
    assert_eq!(switch_now(&st.main).await, AutoInstall::OnRequest);
}

const SECOND_SIGNATURE: &str = "Другий підпис випуску (потрібен для встановлення)";

/// Design §12.2: the block names what the release's second signature showed — nothing before
/// a check; after a check against a source without `.sig2`, "missing" — under a row that says
/// it is required (no longer «лише звіт»), and the release is NOT staged (nothing to install).
#[tokio::test(flavor = "multi_thread")]
async fn the_update_block_names_what_the_second_signature_showed() {
    let server = wiremock::MockServer::start().await;
    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    publish_with(&server, &pkcs8, b"package 9.4.2", None).await;
    let st = stand_with(
        true,
        UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
            ..UpdatesCfg::default()
        },
        rooted(public),
    )
    .await;
    let (cookie, _) = sign_in(&st.router).await;
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    assert!(
        seen(&r).contains(&format!("{SECOND_SIGNATURE} —")),
        "{}",
        r.body
    );
    assert!(!r.body.contains("лише звіт"), "{}", r.body);

    let checked = st.updates.check().await;
    assert_eq!(
        checked,
        Err(
            "release 9.4.2 waits for the second signature (missing): it is downloaded and \
             installed only when 2 distinct keys of the trust root sign its manifest; nothing \
             was changed"
                .to_string()
        )
    );
    let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r);
    assert!(
        text.contains(&format!(
            "{SECOND_SIGNATURE} 9.4.2: missing: the update source has no second signature \
             file (.sig2)"
        )),
        "{text}"
    );
    assert!(text.contains("Завантажена версія —"), "{text}");
    assert!(!r.body.contains(INSTALL_FORM), "nothing staged: no button");
    assert_eq!(package_requests(&server).await, 0);
}

/// The admin page's refusal of a release that waits for its second signature, `why` being
/// what it waits for.
fn page_refusal(why: &str) -> String {
    format!(
        "Не встановлено: випуск 9.4.2 чекає на другий підпис ({why}). Шлюз встановлює випуск \
         лише тоді, коли його маніфест підписали 2 різні ключі випуску. Нічого не змінено."
    )
}

/// The `UPDATE_INSTALL_REFUSED_SECOND_SIGNATURE` rows' payloads, oldest first.
async fn install_refused_rows(main: &SqlitePool) -> Vec<serde_json::Value> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE entity_type = 'update' \
         AND event_type = ? ORDER BY audit_id",
    )
    .bind(prro::update::events::INSTALL_REFUSED_SECOND_SIGNATURE)
    .fetch_all(main)
    .await
    .unwrap();
    rows.iter()
        .map(|p| serde_json::from_str(p).unwrap())
        .collect()
}

/// [`stand_with`] over the source `server` with the rehearsal root of [`rooted`], attached to
/// a quiet service.
async fn sourced(server: &wiremock::MockServer, public: [u8; 32]) -> Stand {
    let st = stand_with(
        true,
        UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
            ..UpdatesCfg::default()
        },
        rooted(public),
    )
    .await;
    st.updates
        .attach(Arc::new(Fixed(Snapshot::default())), st.main.clone());
    st
}

/// The button installs a release whose `.sig` is by the release key and `.sig2` by another
/// key of the root — the second one, or the third.
#[tokio::test(flavor = "multi_thread")]
async fn the_install_button_installs_a_release_signed_by_two_keys_of_the_root() {
    for n in [0, 1] {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
        let body = b"package 9.4.2";
        publish_with(&server, &pkcs8, body, line_by(&root_key(n).0, body)).await;
        let st = sourced(&server, public).await;
        assert_eq!(
            st.updates.check().await,
            Ok("9.4.2 (urgent) is downloaded, verified and staged".to_string())
        );
        let (cookie, csrf) = sign_in(&st.router).await;
        let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
        assert!(r.body.contains(INSTALL_FORM), "{}", r.body);
        let r = send(
            &st.router,
            post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
        )
        .await;
        ok_page(&r);
        assert!(seen(&r).contains("installing 9.4.2"), "{n}: {}", r.body);
        let asked = st.updates.take_install_request().expect("asked for");
        assert_eq!(std::fs::read(&asked.package).unwrap(), body);
        assert_eq!(package_requests(&server).await, 1);
        assert_eq!(page_installs(&st.main).await, vec![true]);
        assert!(install_refused_rows(&st.main).await.is_empty());
    }
}

/// `.sig2` missing, by the release key again, by a key outside the root, malformed, too large,
/// or not fetched: the page names the release's second signature, offers no button (nothing is
/// staged), and the button's request is refused with the page's own words — the release waits;
/// nothing was changed: no install asked for, the package never asked of the source, nothing
/// staged, nothing remembered as failed; one audit row of its own (entrance `admin_ui`).
#[tokio::test(flavor = "multi_thread")]
async fn the_install_button_refuses_a_release_whose_second_signature_is_not_enough() {
    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    let (stranger, _) = prro::update::manifest::generate_key_pair().unwrap();
    let body: &[u8] = b"package 9.4.2";
    let cases: Vec<(&str, Option<ResponseTemplate>, &str)> = vec![
        ("missing", None, "missing"),
        (
            "the release key again",
            line_by(&pkcs8, body),
            "not enough: 1 of 2",
        ),
        ("a stranger", line_by(&stranger, body), "not enough: 1 of 2"),
        (
            "malformed",
            Some(ResponseTemplate::new(200).set_body_string("ed25519 00\n")),
            "refused: line 1 of the signature file: an `ed25519` signature is 128 hex digits",
        ),
        (
            "too large",
            Some(
                ResponseTemplate::new(200).set_body_string(format!("x {}\n", "00".repeat(40_000))),
            ),
            "refused: larger than 65536 bytes",
        ),
        (
            "not fetched",
            Some(ResponseTemplate::new(500)),
            "not fetched: ",
        ),
    ];
    for (name, second, expected) in cases {
        let server = wiremock::MockServer::start().await;
        publish_with(&server, &pkcs8, body, second).await;
        let st = sourced(&server, public).await;
        assert!(st.updates.check().await.is_err(), "{name}");
        let shown = st.updates.status().install_waits.unwrap_or_default();
        let why = shown
            .strip_prefix("9.4.2 waits for the second signature (")
            .and_then(|w| w.strip_suffix(')'))
            .unwrap_or_else(|| panic!("{name}: {shown}"))
            .to_string();
        if expected.ends_with(": ") {
            assert!(why.starts_with(expected), "{name}: {why}");
        } else {
            assert_eq!(why, expected, "{name}");
        }
        let (cookie, csrf) = sign_in(&st.router).await;
        let r = send(&st.router, get("/shliuz", Some(&cookie))).await;
        ok_page(&r);
        assert!(
            seen(&r).contains(&format!("{SECOND_SIGNATURE} 9.4.2: ")),
            "{name}: {}",
            r.body
        );
        assert!(
            !r.body.contains(INSTALL_FORM),
            "{name}: a button to install"
        );
        let r = send(
            &st.router,
            post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
        )
        .await;
        ok_page(&r);
        assert!(
            r.body.contains(&esc(&page_refusal(&why))),
            "{name}: {}",
            r.body
        );
        assert!(!seen(&r).contains("installing"), "{name}");
        assert!(st.updates.take_install_request().is_none(), "{name}");
        assert_eq!(package_requests(&server).await, 0, "{name}");
        assert!(st.updates.staged().is_none(), "{name}");
        assert_eq!(
            state::load(&st.updates.layout().state_file()).unwrap(),
            None,
            "{name}: nothing remembered"
        );
        assert_eq!(page_installs(&st.main).await, vec![false], "{name}");
        assert_eq!(
            install_refused_rows(&st.main).await,
            vec![serde_json::json!({ "version": "9.4.2", "why": why, "via": "admin_ui" })],
            "{name}"
        );
    }
}

/// A staged release whose second signature is not enough (only the test seam stages one — the
/// check never does) is refused by the button with the page's own words, whatever the rules
/// say; nothing is asked for. "Enough" is installed.
#[tokio::test]
async fn the_install_button_refuses_a_staged_release_whose_second_signature_is_not_enough() {
    let st = stand(true, UpdatesCfg::default()).await;
    st.updates
        .attach(Arc::new(Fixed(Snapshot::default())), st.main.clone());
    let (cookie, csrf) = sign_in(&st.router).await;
    let mut held = staged(Urgency::Urgent);
    held.second_signature = SecondSignature::NotEnough { keys: 1, needed: 2 };
    st.updates.set_staged(Some(held));
    let r = send(
        &st.router,
        post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    ok_page(&r);
    assert!(
        r.body.contains(&esc(&page_refusal("not enough: 1 of 2"))),
        "{}",
        r.body
    );
    assert!(!seen(&r).contains("installing"), "{}", r.body);
    assert!(st.updates.take_install_request().is_none());
    st.updates.set_staged(Some(staged(Urgency::Urgent)));
    let r = send(
        &st.router,
        post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    assert!(seen(&r).contains("installing 9.4.2"), "{}", r.body);
    assert!(st.updates.take_install_request().is_some());
    assert_eq!(page_installs(&st.main).await, vec![false, true]);
}

/// «Спробувати ще раз» (the operator's `check --retry-failed`) does not take a release that
/// waits for its second signature: the package is not asked of the source, nothing is staged,
/// the failed package stays remembered as it was.
#[tokio::test(flavor = "multi_thread")]
async fn the_retry_button_does_not_take_a_release_that_waits() {
    let server = wiremock::MockServer::start().await;
    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    publish_with(&server, &pkcs8, b"package 9.4.2", None).await;
    let st = sourced(&server, public).await;
    state_file_failed(&st.updates, b"package 9.4.2");
    let before = state::load(&st.updates.layout().state_file()).unwrap();
    let (cookie, csrf) = sign_in(&st.router).await;
    let r = send(
        &st.router,
        post(RETRY, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    ok_page(&r);
    assert!(
        seen(&r).contains("release 9.4.2 waits for the second signature (missing)"),
        "{}",
        r.body
    );
    assert_eq!(package_requests(&server).await, 0);
    assert!(st.updates.staged().is_none());
    assert_eq!(
        state::load(&st.updates.layout().state_file()).unwrap(),
        before
    );
}

/// "Only by the button" ON: the button refuses a release without its second signature (and
/// nothing was downloaded for it); once `.sig2` is there the check stages it and the button
/// installs it.
#[tokio::test(flavor = "multi_thread")]
async fn with_the_ban_on_the_install_button_installs_only_with_the_second_signature() {
    let server = wiremock::MockServer::start().await;
    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    let body: &[u8] = b"package 9.4.2";
    publish_with(&server, &pkcs8, body, None).await;
    let st = sourced(&server, public).await;
    let (cookie, csrf) = sign_in(&st.router).await;
    let r = send(
        &st.router,
        post(
            AUTO,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("auto", "off")],
        ),
    )
    .await;
    ok_page(&r);
    assert_eq!(switch_now(&st.main).await, AutoInstall::OnRequest);
    assert!(st.updates.check().await.is_err());
    let r = send(
        &st.router,
        post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    assert!(
        r.body.contains(&esc(&page_refusal("missing"))),
        "{}",
        r.body
    );
    assert!(st.updates.take_install_request().is_none());
    assert_eq!(package_requests(&server).await, 0);

    server.reset().await;
    publish(&server, &pkcs8, body).await;
    assert!(st.updates.check().await.unwrap().contains("staged"));
    let r = send(
        &st.router,
        post(INSTALL, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    assert!(seen(&r).contains("installing 9.4.2"), "{}", r.body);
    assert!(st.updates.take_install_request().is_some());
    assert_eq!(page_installs(&st.main).await, vec![false, true]);
}
