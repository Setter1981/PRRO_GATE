//! The service picks up cashiers added or changed while it runs
//! (`runtime::registry_reload`).
//!
//! What is pinned: HOW a change is noticed (a fingerprint of what the registry is built
//! from); WHAT a reload may do to a register (take the new binding, keep the old one, leave
//! a register out) — above all that it never takes a working register down and never
//! changes who signs in the middle of a shift; and that the loop does it by itself.

mod common;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::{node_state, operators as ops_repo};
use prro::runtime::bindings::{
    registry_channel, BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
    RegistryPublisher,
};
use prro::runtime::coding::Coding;
use prro::runtime::registry_reload::{
    fingerprint, judge, reload_and_publish, spawn_watch_loop, KeepWhy, Reloader, Signers, Verdict,
};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::error::DpsError;
use prro::App;

use common::StubDpsChannel;

const FN: &str = "4000000001";
const OTHER_FN: &str = "4000000002";
const LATE_FN: &str = "4000000003";
const PRIMARY: &str = "3000000001";
const SECOND: &str = "3000000002";

// ── the decision (pure) ────────────────────────────────────────────────────

fn signers(primary: &str, loaded: &[(&str, &[u8])]) -> Signers {
    Signers {
        primary: primary.to_string(),
        loaded: loaded
            .iter()
            .map(|(id, cert)| (id.to_string(), cert.to_vec()))
            .collect(),
    }
}

#[test]
fn a_register_whose_key_no_longer_loads_keeps_what_it_had_whatever_its_shift() {
    let old = signers(PRIMARY, &[(PRIMARY, b"a")]);
    for shift_closed in [true, false] {
        assert_eq!(
            judge(Some(&old), None, shift_closed, true),
            Some(Verdict::KeepOld(KeepWhy::KeyNoLongerLoads))
        );
    }
    assert_eq!(judge(None, None, true, true), None);
}

#[test]
fn a_register_that_gets_its_first_key_is_served_only_if_it_existed_at_start() {
    let new = signers(PRIMARY, &[(PRIMARY, b"a")]);
    for shift_closed in [true, false] {
        assert_eq!(
            judge(None, Some(&new), shift_closed, true),
            Some(Verdict::TakeNew)
        );
        assert_eq!(
            judge(None, Some(&new), shift_closed, false),
            Some(Verdict::LeaveOut)
        );
    }
}

#[test]
fn with_a_closed_shift_any_change_is_taken() {
    let old = signers(PRIMARY, &[(PRIMARY, b"a"), (SECOND, b"b")]);
    for new in [
        signers(PRIMARY, &[(PRIMARY, b"CHANGED"), (SECOND, b"b")]),
        signers(SECOND, &[(PRIMARY, b"a"), (SECOND, b"b")]),
        signers(PRIMARY, &[(PRIMARY, b"a")]),
    ] {
        assert_eq!(
            judge(Some(&old), Some(&new), true, true),
            Some(Verdict::TakeNew),
            "{new:?}"
        );
    }
}

#[test]
fn with_a_shift_that_is_not_closed_only_added_cashiers_are_taken() {
    let old = signers(PRIMARY, &[(PRIMARY, b"a")]);
    // A cashier added; nothing else touched.
    let grew = signers(PRIMARY, &[(PRIMARY, b"a"), (SECOND, b"b")]);
    assert_eq!(
        judge(Some(&old), Some(&grew), false, true),
        Some(Verdict::TakeNew)
    );
    // Nothing changed at all.
    assert_eq!(
        judge(Some(&old), Some(&old.clone()), false, true),
        Some(Verdict::TakeNew)
    );

    let both = signers(PRIMARY, &[(PRIMARY, b"a"), (SECOND, b"b")]);
    for (what, new) in [
        (
            "the primary's key replaced",
            signers(PRIMARY, &[(PRIMARY, b"CHANGED"), (SECOND, b"b")]),
        ),
        (
            "another cashier's key replaced",
            signers(PRIMARY, &[(PRIMARY, b"a"), (SECOND, b"CHANGED")]),
        ),
        (
            "another cashier made the primary",
            signers(SECOND, &[(PRIMARY, b"a"), (SECOND, b"b")]),
        ),
        ("a cashier gone", signers(PRIMARY, &[(PRIMARY, b"a")])),
    ] {
        assert_eq!(
            judge(Some(&both), Some(&new), false, true),
            Some(Verdict::KeepOld(KeepWhy::ShiftNotClosed)),
            "{what}"
        );
    }
}

// ── against a database ─────────────────────────────────────────────────────

/// Keys whose certificate, or failure to load, the test decides per operator.
#[derive(Default)]
struct Keys {
    certs: Mutex<HashMap<String, Vec<u8>>>,
    broken: Mutex<HashSet<String>>,
}

impl Keys {
    fn cert(&self, operator_id: &str, cert: &[u8]) {
        self.certs
            .lock()
            .unwrap()
            .insert(operator_id.to_string(), cert.to_vec());
    }
    fn break_key(&self, operator_id: &str) {
        self.broken.lock().unwrap().insert(operator_id.to_string());
    }
}

#[async_trait]
impl OperatorKeyLoader for Keys {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        if self.broken.lock().unwrap().contains(operator_id) {
            return Err(KeyLoadFailure::Other("the key file is gone".into()));
        }
        let cert = self
            .certs
            .lock()
            .unwrap()
            .get(operator_id)
            .cloned()
            .unwrap_or_else(|| operator_id.as_bytes().to_vec());
        let mut ctx = common::det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(operator_id.to_string(), [7u8; 32], cert);
        Ok(ctx)
    }
}

struct Stand {
    _dir: tempfile::TempDir,
    app: App,
    keys: Arc<Keys>,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    key_dir: std::path::PathBuf,
    /// The fingerprint taken before the first registry was built, as the service does.
    built_from: String,
}

async fn register(app: &App, fiscal_number: &str, shift: ShiftState) {
    fn_repo::insert(
        app.db(),
        &NewFnConfig {
            fiscal_number: fiscal_number.into(),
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
    node_state::upsert_initial(app.db(), fiscal_number, NodeMode::Online, shift, 1)
        .await
        .unwrap();
}

async fn operator(s: &Stand, fiscal_number: &str, operator_id: &str) {
    operator_in(&s.app, &s.key_dir, fiscal_number, operator_id).await
}

async fn operator_in(app: &App, key_dir: &Path, fiscal_number: &str, operator_id: &str) {
    let key_path = key_dir.join(format!("{fiscal_number}-{operator_id}.dat"));
    std::fs::write(&key_path, b"key").unwrap();
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: operator_id.into(),
            fiscal_number: fiscal_number.into(),
            name: operator_id.into(),
            key_path: key_path.display().to_string(),
            key_pass_enc: Coding::encode(b"secret1").expect("encode"),
        },
    )
    .await
    .unwrap();
}

fn channel() -> Arc<dyn DpsChannel> {
    Arc::new(StubDpsChannel::new(Err(DpsError::Transport(
        "not used".into(),
    ))))
}

fn reloader(s: &Stand, known: &[&str], every: Duration) -> Reloader {
    Reloader {
        endpoint: "http://127.0.0.1:1".into(),
        dps: channel(),
        test_route: None,
        loader: s.keys.clone(),
        known_at_start: known.iter().map(|f| f.to_string()).collect(),
        every,
        built_from: Some(s.built_from.clone()),
    }
}

/// A service "at start": `FN` with its primary cashier and a shift in the given state.
async fn stand(shift: ShiftState) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("r.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let app = App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ))
        .unwrap(),
    )
    .await
    .unwrap();
    let key_dir = dir.path().join("keys");
    std::fs::create_dir_all(&key_dir).unwrap();
    register(&app, FN, shift).await;
    operator_in(&app, &key_dir, FN, PRIMARY).await;
    let keys = Arc::new(Keys::default());
    let built_from = fingerprint(&app).await.unwrap();
    let first =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), channel(), keys.as_ref())
            .await
            .unwrap();
    let (publisher, live) = registry_channel(Arc::new(first));
    Stand {
        _dir: dir,
        app,
        keys,
        live,
        publisher,
        key_dir,
        built_from,
    }
}

async fn audit(app: &App, event: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT entity_id FROM audit_log WHERE entity_type = 'registry' AND event_type = ? \
         ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(app.db())
    .await
    .unwrap()
}

fn cert_of(live: &RegistryHandle, fiscal_number: &str, operator_id: &str) -> Option<Vec<u8>> {
    live.current()
        .get(fiscal_number)?
        .loaded_operator_certs()
        .into_iter()
        .find(|(id, _)| id == operator_id)
        .map(|(_, cert)| cert)
}

async fn close_shift(app: &App, fiscal_number: &str) {
    sqlx::query("UPDATE node_state SET shift_state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(fiscal_number)
        .execute(app.db())
        .await
        .unwrap();
}

// ── how a change is noticed ────────────────────────────────────────────────

#[tokio::test]
async fn the_fingerprint_moves_with_what_the_registry_is_built_from_and_only_then() {
    let s = stand(ShiftState::Closed).await;
    let first = fingerprint(&s.app).await.unwrap();
    assert_eq!(fingerprint(&s.app).await.unwrap(), first, "nothing changed");

    // Things a reload does not care about do not move it: a document, a shift.
    close_shift(&s.app, FN).await;
    assert_eq!(fingerprint(&s.app).await.unwrap(), first);

    // A cashier added.
    operator(&s, FN, SECOND).await;
    let with_second = fingerprint(&s.app).await.unwrap();
    assert_ne!(with_second, first);

    // A key file replaced at the same path.
    let key_file = s.key_dir.join(format!("{FN}-{PRIMARY}.dat"));
    std::fs::write(&key_file, b"another key, longer").unwrap();
    let key_replaced = fingerprint(&s.app).await.unwrap();
    assert_ne!(key_replaced, with_second);

    // A key file gone.
    std::fs::remove_file(&key_file).unwrap();
    let key_gone = fingerprint(&s.app).await.unwrap();
    assert_ne!(key_gone, key_replaced);

    // A password stored anew for the same key.
    sqlx::query("UPDATE operators SET key_pass_enc = x'0102' WHERE operator_id = ?")
        .bind(SECOND)
        .execute(s.app.db_secure())
        .await
        .unwrap();
    let password_changed = fingerprint(&s.app).await.unwrap();
    assert_ne!(password_changed, key_gone);

    // A register's own settings.
    sqlx::query("UPDATE fiscal_number_config SET tax_number = '87654321' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(s.app.db())
        .await
        .unwrap();
    let register_changed = fingerprint(&s.app).await.unwrap();
    assert_ne!(register_changed, password_changed);

    // A register added.
    register(&s.app, OTHER_FN, ShiftState::Closed).await;
    assert_ne!(fingerprint(&s.app).await.unwrap(), register_changed);
}

// ── what a reload does ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_cashier_added_while_the_service_runs_can_sign_even_in_an_open_shift() {
    let s = stand(ShiftState::Opened).await;
    assert!(s
        .live
        .current()
        .get(FN)
        .unwrap()
        .signer_for(Some(SECOND))
        .is_err());
    operator(&s, FN, SECOND).await;

    let done = reload_and_publish(
        &s.app,
        &reloader(&s, &[FN], Duration::from_secs(5)),
        &s.live,
        &s.publisher,
    )
    .await
    .unwrap();

    assert_eq!(done.taken, vec![FN]);
    assert!(done.deferred.is_empty() && done.kept.is_empty() && done.left_out.is_empty());
    let registry = s.live.current();
    let binding = registry.get(FN).unwrap();
    assert!(binding.signer_for(Some(SECOND)).is_ok());
    assert!(binding.signer_for(Some(PRIMARY)).is_ok());
    assert_eq!(audit(&s.app, "REGISTRY_RELOADED").await, vec![FN]);
}

#[tokio::test]
async fn a_replaced_key_waits_for_the_shift_to_close() {
    let s = stand(ShiftState::Opened).await;
    let before = cert_of(&s.live, FN, PRIMARY).unwrap();
    s.keys.cert(PRIMARY, b"the replaced key");
    let reloader = reloader(&s, &[FN], Duration::from_secs(5));

    let done = reload_and_publish(&s.app, &reloader, &s.live, &s.publisher)
        .await
        .unwrap();

    assert_eq!(done.deferred, vec![FN]);
    assert!(done.taken.is_empty());
    assert_eq!(
        cert_of(&s.live, FN, PRIMARY).unwrap(),
        before,
        "the shift goes on with the key it was opened with"
    );
    assert_eq!(
        audit(&s.app, "REGISTRY_RELOAD_DEFERRED_SHIFT_OPEN").await,
        vec![FN]
    );

    close_shift(&s.app, FN).await;
    let done = reload_and_publish(&s.app, &reloader, &s.live, &s.publisher)
        .await
        .unwrap();

    assert_eq!(done.taken, vec![FN]);
    assert_eq!(
        cert_of(&s.live, FN, PRIMARY).unwrap(),
        b"the replaced key".to_vec()
    );
}

#[tokio::test]
async fn a_key_that_no_longer_loads_does_not_take_the_register_down() {
    for shift in [ShiftState::Opened, ShiftState::Closed] {
        let s = stand(shift).await;
        let before = s.live.current();
        s.keys.break_key(PRIMARY);

        let done = reload_and_publish(
            &s.app,
            &reloader(&s, &[FN], Duration::from_secs(5)),
            &s.live,
            &s.publisher,
        )
        .await
        .unwrap();

        assert_eq!(done.kept, vec![FN], "{shift:?}");
        let after = s.live.current();
        // The very binding it had.
        assert!(std::ptr::eq(
            before.get(FN).unwrap(),
            after.get(FN).unwrap()
        ));
        assert_eq!(
            audit(&s.app, "REGISTRY_RELOAD_KEPT_OLD_BINDING").await,
            vec![FN]
        );
    }
}

#[tokio::test]
async fn a_register_added_after_start_is_left_out_and_one_that_was_there_is_served() {
    let s = stand(ShiftState::Closed).await;
    // A register that existed at start without a cashier, and one added while running.
    register(&s.app, OTHER_FN, ShiftState::Closed).await;
    register(&s.app, LATE_FN, ShiftState::Closed).await;
    operator(&s, OTHER_FN, PRIMARY).await;
    operator(&s, LATE_FN, PRIMARY).await;
    let before = s.live.current();

    let done = reload_and_publish(
        &s.app,
        &reloader(&s, &[FN, OTHER_FN], Duration::from_secs(5)),
        &s.live,
        &s.publisher,
    )
    .await
    .unwrap();

    assert_eq!(done.taken, vec![OTHER_FN]);
    assert_eq!(done.left_out, vec![LATE_FN]);
    let after = s.live.current();
    assert!(after.get(OTHER_FN).is_some());
    assert!(after.get(LATE_FN).is_none());
    assert_eq!(
        audit(&s.app, "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART").await,
        vec![LATE_FN]
    );
    // The register nothing changed for keeps the very binding it had.
    assert!(std::ptr::eq(
        before.get(FN).unwrap(),
        after.get(FN).unwrap()
    ));
}

#[tokio::test]
async fn a_reload_waits_for_a_request_of_the_register_that_is_in_flight() {
    let s = stand(ShiftState::Closed).await;
    operator(&s, FN, SECOND).await;
    // A request of the register is being served: it holds the register's gate.
    let in_flight = s.app.acquire_fn_gate(FN).await;
    let reloader = reloader(&s, &[FN], Duration::from_secs(5));

    let blocked = tokio::time::timeout(
        Duration::from_millis(300),
        reload_and_publish(&s.app, &reloader, &s.live, &s.publisher),
    )
    .await;
    assert!(blocked.is_err(), "the reload must wait for the gate");
    assert!(
        s.live
            .current()
            .get(FN)
            .unwrap()
            .signer_for(Some(SECOND))
            .is_err(),
        "nothing was published meanwhile"
    );

    drop(in_flight);
    let done = reload_and_publish(&s.app, &reloader, &s.live, &s.publisher)
        .await
        .unwrap();
    assert_eq!(done.taken, vec![FN]);
}

// ── the loop does it by itself ─────────────────────────────────────────────

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never happened: {what}");
}

#[tokio::test]
async fn the_running_service_picks_a_new_cashier_up_by_itself_and_stops_when_asked() {
    let Stand {
        _dir,
        app,
        keys,
        live,
        publisher,
        key_dir,
        built_from,
    } = stand(ShiftState::Opened).await;
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let watch = spawn_watch_loop(
        app.clone(),
        Reloader {
            endpoint: "http://127.0.0.1:1".into(),
            dps: channel(),
            test_route: None,
            loader: keys.clone(),
            known_at_start: [FN.to_string()].into_iter().collect(),
            every: Duration::from_millis(40),
            built_from: Some(built_from),
        },
        live.clone(),
        publisher,
        stopping,
    );
    // Nothing changed: a few looks later the registry is the one it started with.
    let first = live.current();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        Arc::ptr_eq(&first, &live.current()),
        "no reload without a change"
    );

    // What `prro admin add-operator` does beside the service.
    operator_in(&app, &key_dir, FN, SECOND).await;

    until("the new cashier can sign", || {
        live.current()
            .get(FN)
            .is_some_and(|b| b.signer_for(Some(SECOND)).is_ok())
    })
    .await;
    // Picked up once: the looks that follow find nothing new and leave the registry alone.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let settled = live.current();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        Arc::ptr_eq(&settled, &live.current()),
        "a change is applied once, not on every look"
    );

    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), watch)
        .await
        .expect("the loop stops")
        .expect("joined")
        .expect("cleanly");
}

#[tokio::test]
async fn a_deferred_change_is_taken_by_the_loop_once_the_shift_closes() {
    let Stand {
        _dir,
        app,
        keys,
        live,
        publisher,
        key_dir: _,
        built_from,
    } = stand(ShiftState::Opened).await;
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let watch = spawn_watch_loop(
        app.clone(),
        Reloader {
            endpoint: "http://127.0.0.1:1".into(),
            dps: channel(),
            test_route: None,
            loader: keys.clone(),
            known_at_start: [FN.to_string()].into_iter().collect(),
            every: Duration::from_millis(40),
            built_from: Some(built_from),
        },
        live.clone(),
        publisher,
        stopping,
    );
    let before = cert_of(&live, FN, PRIMARY).unwrap();
    // The primary's key is replaced mid-shift: the file changes (that is what is noticed)
    // and it now loads as another certificate.
    keys.cert(PRIMARY, b"the replaced key");
    let key_file = sqlx::query_scalar::<_, String>("SELECT key_path FROM operators LIMIT 1")
        .fetch_one(app.db_secure())
        .await
        .unwrap();
    std::fs::write(&key_file, b"another key, longer").unwrap();

    // Noticed and deferred …
    let pool = app.db().clone();
    for _ in 0..200 {
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'REGISTRY_RELOAD_DEFERRED_SHIFT_OPEN'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if rows > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(cert_of(&live, FN, PRIMARY).unwrap(), before);

    // … and taken once the shift is closed, with nothing else changing.
    close_shift(&app, FN).await;
    until("the replaced key is in force", || {
        cert_of(&live, FN, PRIMARY).as_deref() == Some(b"the replaced key".as_slice())
    })
    .await;

    stop.send(true).unwrap();
    watch.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_change_made_before_the_loop_first_looks_is_not_missed() {
    let Stand {
        _dir,
        app,
        keys,
        live,
        publisher,
        key_dir,
        built_from,
    } = stand(ShiftState::Closed).await;
    // The cashier is added after the registry was built and BEFORE the loop exists: what
    // the registry was built from is older than what the loop will find at its first look.
    operator_in(&app, &key_dir, FN, SECOND).await;
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let watch = spawn_watch_loop(
        app.clone(),
        Reloader {
            endpoint: "http://127.0.0.1:1".into(),
            dps: channel(),
            test_route: None,
            loader: keys.clone(),
            known_at_start: [FN.to_string()].into_iter().collect(),
            every: Duration::from_millis(40),
            built_from: Some(built_from),
        },
        live.clone(),
        publisher,
        stopping,
    );

    until("the cashier added in between can sign", || {
        live.current()
            .get(FN)
            .is_some_and(|b| b.signer_for(Some(SECOND)).is_ok())
    })
    .await;

    stop.send(true).unwrap();
    watch.await.unwrap().unwrap();
}

// ── the whole service ──────────────────────────────────────────────────────

#[tokio::test]
async fn the_service_run_with_a_reloader_picks_a_new_cashier_up() {
    let Stand {
        _dir,
        app,
        keys,
        live,
        publisher,
        key_dir,
        built_from,
    } = stand(ShiftState::Closed).await;
    let reloader = Reloader {
        endpoint: "http://127.0.0.1:1".into(),
        dps: channel(),
        test_route: None,
        loader: keys.clone(),
        known_at_start: [FN.to_string()].into_iter().collect(),
        every: Duration::from_millis(40),
        built_from: Some(built_from),
    };
    // The supervisor as `prro serve` runs it, with the watcher among its loops. A cashier
    // is added while it runs; it runs until that cashier can sign (twenty seconds at most).
    let watched = live.clone();
    let (added_app, added_dir) = (app.clone(), key_dir.clone());
    let cashier_signs = async move {
        operator_in(&added_app, &added_dir, FN, SECOND).await;
        for _ in 0..400 {
            if watched
                .current()
                .get(FN)
                .is_some_and(|b| b.signer_for(Some(SECOND)).is_ok())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    prro::runtime::supervisor::run_with_reload(
        app,
        live.clone(),
        publisher,
        reloader,
        cashier_signs,
    )
    .await
    .expect("the service runs and stops");

    assert!(
        live.current()
            .get(FN)
            .unwrap()
            .signer_for(Some(SECOND))
            .is_ok(),
        "the running service picked the cashier up"
    );
}
