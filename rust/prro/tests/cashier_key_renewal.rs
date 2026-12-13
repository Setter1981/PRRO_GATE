//! A cashier's key renewed (staged, then switched when he has no open shift of his own) and a
//! cashier removed — `prro::cashier_keys`, the one implementation behind
//! `prro admin renew-operator-key` / `remove-operator` and the admin cashier page.
//!
//! The keys are stand-ins: a loader over a map of paths whose certificates are minimal DER
//! structures carrying only what the gateway reads from them — the subject (the holder's tax
//! number, `serialNumber=TINUA-…`). No crypto is made up: nothing here is signed.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use prro::cashier_keys::{
    self, opener_key_at_shift_open, ChangeError, Lease, OpenerKey, PrimaryOutcome, Refusal,
    RenewInput, SwitchOutcome,
};
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::{node_state, operators as ops_repo};
use prro::runtime::bindings::{
    registry_channel, BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
    RegistryPublisher, SignerSelectError,
};
use prro::runtime::coding::Coding;
use prro::runtime::registry_reload::{fingerprint, reload_and_publish, Reloader};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::error::DpsError;
use prro::App;
use zeroize::Zeroizing;

const FN: &str = "4000000001";
/// The primary cashier, and another one.
const IVAN: &str = "1111111111";
const PETRO: &str = "2222222222";
const PASSWORD: &[u8] = b"secret1";
const NEW_PASSWORD: &[u8] = b"new secret";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-12T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

// ── stand-in certificates ──────────────────────────────────────────────────

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 0x80 {
        out.push(n as u8);
    } else if n < 0x100 {
        out.extend([0x81, n as u8]);
    } else {
        out.extend([0x82, (n >> 8) as u8, n as u8]);
    }
    out.extend_from_slice(content);
    out
}

fn name(attrs: &[(&[u8], &str)]) -> Vec<u8> {
    let mut rdns = Vec::new();
    for (oid, value) in attrs {
        let atv = tlv(
            0x30,
            &[tlv(0x06, oid), tlv(0x0c, value.as_bytes())].concat(),
        );
        rdns.extend(tlv(0x31, &atv));
    }
    tlv(0x30, &rdns)
}

/// A certificate structure whose subject carries `serial` (e.g. `TINUA-1111111111`);
/// `discriminator` makes two certificates of one person differ.
fn cert(serial: Option<&str>, discriminator: u8) -> Vec<u8> {
    let mut subject: Vec<(&[u8], &str)> = vec![(&[0x55, 0x04, 0x03], "Касир")];
    if let Some(s) = serial {
        subject.push((&[0x55, 0x04, 0x05], s));
    }
    let tbs = [
        tlv(0x02, &[discriminator]),
        tlv(0x30, &[]),
        name(&[(&[0x55, 0x04, 0x03], "Test CA")]),
        tlv(
            0x30,
            &[tlv(0x17, b"250101000000Z"), tlv(0x17, b"301231000000Z")].concat(),
        ),
        name(&subject),
    ]
    .concat();
    tlv(0x30, &tlv(0x30, &tbs))
}

fn tin(inn: &str) -> String {
    format!("TINUA-{inn}")
}

// ── a loader over a map of paths ───────────────────────────────────────────

/// One key file: its certificate, its end of validity and the password that opens it.
type KeyFile = (Vec<u8>, DateTime<Utc>, Vec<u8>);

/// Key files by path.
#[derive(Default)]
struct Disk {
    files: Mutex<HashMap<String, KeyFile>>,
    /// How many times a key was opened.
    loads: std::sync::atomic::AtomicUsize,
}

impl Disk {
    fn put(&self, path: &str, cert: Vec<u8>, valid_to: DateTime<Utc>, password: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), (cert, valid_to, password.to_vec()));
    }
    fn remove(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
    }
}

#[async_trait]
impl OperatorKeyLoader for Disk {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = key_path.to_str().unwrap().to_string();
        let Some((cert, valid_to, pw)) = self.files.lock().unwrap().get(&path).cloned() else {
            return Err(KeyLoadFailure::FileNotFound(PathBuf::from(path)));
        };
        if pw != password {
            return Err(KeyLoadFailure::WrongPassword(PathBuf::from(path)));
        }
        let mut ctx = common::det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test_valid_until(
            operator_id.to_string(),
            [7u8; 32],
            cert,
            valid_to,
        );
        Ok(ctx)
    }
}

// ── the stand ──────────────────────────────────────────────────────────────

struct Stand {
    _dir: tempfile::TempDir,
    app: App,
    disk: Arc<Disk>,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    built_from: String,
}

fn old_path(inn: &str) -> String {
    format!("/keys/{inn}-old.jks")
}
const NEW_PATH: &str = "/keys/1111111111-new.jks";

fn ivan_old_cert() -> Vec<u8> {
    cert(Some(&tin(IVAN)), 1)
}
fn ivan_new_cert() -> Vec<u8> {
    cert(Some(&tin(IVAN)), 2)
}

async fn add(app: &App, disk: &Disk, inn: &str, discriminator: u8) {
    disk.put(
        &old_path(inn),
        cert(Some(&tin(inn)), discriminator),
        now() + chrono::Duration::days(30),
        PASSWORD,
    );
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: inn.into(),
            fiscal_number: FN.into(),
            name: format!("Cashier {inn}"),
            key_path: old_path(inn),
            key_pass_enc: Coding::encode(PASSWORD).unwrap(),
        },
    )
    .await
    .unwrap();
}

fn channel() -> Arc<dyn DpsChannel> {
    Arc::new(common::StubDpsChannel::new(Err(DpsError::Transport(
        "not used".into(),
    ))))
}

/// `FN` with IVAN (primary) and PETRO, its shift closed, the registry built as at start.
async fn stand() -> Stand {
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
    fn_repo::insert(
        app.db(),
        &NewFnConfig {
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
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .unwrap();
    let disk = Arc::new(Disk::default());
    add(&app, &disk, IVAN, 1).await;
    add(&app, &disk, PETRO, 9).await;
    let built_from = fingerprint(&app).await.unwrap();
    let first =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), channel(), disk.as_ref())
            .await
            .unwrap();
    let (publisher, live) = registry_channel(Arc::new(first));
    Stand {
        _dir: dir,
        app,
        disk,
        live,
        publisher,
        built_from,
    }
}

async fn reload(s: &Stand) {
    let reloader = Reloader {
        endpoint: "http://127.0.0.1:1".into(),
        dps: channel(),
        test_route: None,
        loader: s.disk.clone(),
        known_at_start: [FN.to_string()].into_iter().collect(),
        every: Duration::from_secs(5),
        built_from: Some(s.built_from.clone()),
    };
    reload_and_publish(&s.app, &reloader, &s.live, &s.publisher)
        .await
        .unwrap();
}

fn cert_in_force(s: &Stand, inn: &str) -> Option<Vec<u8>> {
    s.live
        .current()
        .get(FN)?
        .loaded_operator_certs()
        .into_iter()
        .find(|(id, _)| id == inn)
        .map(|(_, c)| c)
}

/// A shift of `inn` open on `FN` (the shift row and the register's state).
async fn open_shift_by(app: &App, inn: &str) {
    let shift_id: Vec<u8> = uuid_like();
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, opened_by_cashier_id) \
         VALUES (?, ?, 'OPENED', 'ONLINE', ?)",
    )
    .bind(&shift_id)
    .bind(FN)
    .bind(inn)
    .execute(app.db())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE node_state SET shift_state = 'OPENED', current_shift_id = ? \
         WHERE fiscal_number = ?",
    )
    .bind(&shift_id)
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
}

fn uuid_like() -> Vec<u8> {
    use std::sync::atomic::{AtomicU8, Ordering};
    static NEXT: AtomicU8 = AtomicU8::new(1);
    let mut id = vec![0u8; 16];
    id[15] = NEXT.fetch_add(1, Ordering::SeqCst);
    id
}

async fn close_shift(app: &App) {
    sqlx::query("UPDATE shifts SET state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET shift_state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
}

async fn active_row(app: &App, inn: &str) -> ops_repo::OperatorRow {
    ops_repo::find_active_operator(app.db_secure(), FN, inn)
        .await
        .unwrap()
        .expect("an active row")
}

/// `(event_type, payload)` of the operator audit rows, in order.
async fn audits(app: &App) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT event_type, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE entity_type = 'operator' ORDER BY audit_id",
    )
    .fetch_all(app.db())
    .await
    .unwrap()
}

async fn stage(s: &Stand, inn: &str, path: &str) -> Result<cashier_keys::Staged, ChangeError> {
    cashier_keys::stage_next_key(
        s.app.db(),
        s.app.db_secure(),
        s.disk.as_ref(),
        RenewInput {
            fiscal_number: FN.into(),
            operator_id: inn.into(),
            key_path: path.into(),
            password: Zeroizing::new(NEW_PASSWORD.to_vec()),
        },
        now(),
        None,
    )
    .await
}

async fn switch(s: &Stand, inn: &str, at: DateTime<Utc>) -> SwitchOutcome {
    cashier_keys::switch_if_due(
        s.app.db(),
        s.app.db_secure(),
        s.disk.as_ref(),
        FN,
        inn,
        at,
        Lease::Take(&s.app),
        None,
    )
    .await
    .unwrap()
}

fn put_new_key(s: &Stand) {
    s.disk.put(
        NEW_PATH,
        ivan_new_cert(),
        now() + chrono::Duration::days(365),
        NEW_PASSWORD,
    );
}

// ── renewal ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn staged_with_no_open_shift_the_key_switches_at_once_and_the_running_registry_takes_it() {
    let s = stand().await;
    put_new_key(&s);
    let old = active_row(&s.app, IVAN).await;
    let staged = stage(&s, IVAN, NEW_PATH).await.expect("staged");
    assert_eq!(staged.cert_der, ivan_new_cert());
    // Staged only: the current key is untouched until the switch.
    assert_eq!(active_row(&s.app, IVAN).await.id, old.id);

    assert!(matches!(
        switch(&s, IVAN, now()).await,
        SwitchOutcome::Switched { .. }
    ));
    let new = active_row(&s.app, IVAN).await;
    assert_ne!(new.id, old.id, "a new row");
    assert_eq!(new.key_path, NEW_PATH);
    assert_eq!(
        Coding::decode(&new.key_pass_enc).unwrap().as_slice(),
        NEW_PASSWORD
    );
    assert!(new.is_primary, "the primary stays the primary");
    assert_eq!(new.name, old.name);
    assert!(ops_repo::staged_key(s.app.db_secure(), new.id)
        .await
        .unwrap()
        .is_none());
    // The old row is kept, inactive, its staged key cleared.
    let all = ops_repo::list_all(s.app.db_secure()).await.unwrap();
    let kept = all.iter().find(|r| r.id == old.id).expect("old row kept");
    assert!(!kept.is_active);
    assert_eq!(kept.key_path, old_path(IVAN));
    let staged_cols: (Option<String>, Option<Vec<u8>>) =
        sqlx::query_as("SELECT next_key_path, next_key_pass_enc FROM operators WHERE id = ?")
            .bind(old.id)
            .fetch_one(s.app.db_secure())
            .await
            .unwrap();
    assert_eq!(staged_cols, (None, None));

    // Audit: staged, switched — never a password.
    let rows = audits(&s.app).await;
    let events: Vec<_> = rows.iter().map(|(e, _)| e.as_str()).collect();
    assert!(events.ends_with(&[cashier_keys::events::STAGED, cashier_keys::events::SWITCHED]));
    for (_, payload) in &rows {
        assert!(
            !payload.contains("new secret") && !payload.contains("secret1"),
            "{payload}"
        );
    }

    // No restart: the running registry takes the new key at its next look.
    assert_eq!(cert_in_force(&s, IVAN), Some(ivan_old_cert()));
    reload(&s).await;
    assert_eq!(cert_in_force(&s, IVAN), Some(ivan_new_cert()));
}

#[tokio::test]
async fn with_his_shift_open_the_old_key_signs_it_to_its_end_and_the_switch_follows_the_close() {
    let s = stand().await;
    put_new_key(&s);
    open_shift_by(&s.app, IVAN).await;
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let old = active_row(&s.app, IVAN).await;

    assert_eq!(switch(&s, IVAN, now()).await, SwitchOutcome::Waiting);
    assert_eq!(active_row(&s.app, IVAN).await.id, old.id, "not switched");
    reload(&s).await;
    assert_eq!(
        cert_in_force(&s, IVAN),
        Some(ivan_old_cert()),
        "the shift's key stays"
    );

    // The watch loop's pass does the same while the shift is open…
    let mut tried = HashMap::new();
    let n = cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, Duration::ZERO).await;
    assert_eq!(n, 0);
    assert_eq!(active_row(&s.app, IVAN).await.id, old.id);

    // …and switches once the shift is closed.
    close_shift(&s.app).await;
    let n = cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, Duration::ZERO).await;
    assert_eq!(n, 1);
    assert_eq!(active_row(&s.app, IVAN).await.key_path, NEW_PATH);
    reload(&s).await;
    assert_eq!(cert_in_force(&s, IVAN), Some(ivan_new_cert()));
}

#[tokio::test]
async fn a_shift_of_another_cashier_does_not_hold_his_switch_and_the_registry_waits_for_its_close()
{
    let s = stand().await;
    put_new_key(&s);
    open_shift_by(&s.app, PETRO).await;
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    assert!(matches!(
        switch(&s, IVAN, now()).await,
        SwitchOutcome::Switched { .. }
    ));
    // The register's shift is open: the running registry keeps what it had until it closes.
    reload(&s).await;
    assert_eq!(cert_in_force(&s, IVAN), Some(ivan_old_cert()));
    close_shift(&s.app).await;
    reload(&s).await;
    assert_eq!(cert_in_force(&s, IVAN), Some(ivan_new_cert()));
}

#[tokio::test]
async fn a_staged_key_that_cannot_be_loaded_switches_nothing_and_says_why_once() {
    let s = stand().await;
    put_new_key(&s);
    open_shift_by(&s.app, IVAN).await;
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let old = active_row(&s.app, IVAN).await;
    close_shift(&s.app).await;

    // The file is gone by the time the switch is due.
    s.disk.remove(NEW_PATH);
    let out = switch(&s, IVAN, now()).await;
    assert_eq!(
        out,
        SwitchOutcome::KeyFailed {
            problem: "FileNotFound".into()
        }
    );
    assert_eq!(active_row(&s.app, IVAN).await.id, old.id, "old key kept");
    let staged = ops_repo::staged_key(s.app.db_secure(), old.id)
        .await
        .unwrap()
        .expect("still staged");
    assert_eq!(staged.problem.as_deref(), Some("FileNotFound"));
    // Tried again with the same failure: no second audit row.
    switch(&s, IVAN, now()).await;
    let failed = |rows: &[(String, String)]| {
        rows.iter()
            .filter(|(e, _)| e == cashier_keys::events::SWITCH_FAILED)
            .count()
    };
    assert_eq!(failed(&audits(&s.app).await), 1);

    // Back, but its certificate has expired meanwhile: a new reason, a new row.
    put_new_key(&s);
    let out = switch(&s, IVAN, now() + chrono::Duration::days(400)).await;
    assert!(
        matches!(out, SwitchOutcome::KeyFailed { ref problem } if problem.starts_with("Expired")),
        "{out:?}"
    );
    assert_eq!(failed(&audits(&s.app).await), 2);
    assert_eq!(active_row(&s.app, IVAN).await.id, old.id);
    // The registry keeps the old key.
    reload(&s).await;
    assert_eq!(cert_in_force(&s, IVAN), Some(ivan_old_cert()));
}

#[tokio::test]
async fn a_key_of_another_person_or_of_nobody_named_or_the_same_key_is_refused() {
    let s = stand().await;
    let in_force = || async { active_row(&s.app, IVAN).await };
    let before = in_force().await;
    let year = now() + chrono::Duration::days(365);

    s.disk.put(
        "/keys/petro.jks",
        cert(Some(&tin(PETRO)), 3),
        year,
        NEW_PASSWORD,
    );
    let r = stage(&s, IVAN, "/keys/petro.jks").await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::AnotherPerson))),
        "{r:?}"
    );

    s.disk
        .put("/keys/nobody.jks", cert(None, 4), year, NEW_PASSWORD);
    let r = stage(&s, IVAN, "/keys/nobody.jks").await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::PersonUnknown))),
        "{r:?}"
    );

    // His current key again (another file, another password, the same certificate).
    s.disk
        .put("/keys/copy.jks", ivan_old_cert(), year, NEW_PASSWORD);
    let r = stage(&s, IVAN, "/keys/copy.jks").await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::SameKey))),
        "{r:?}"
    );

    // Expired already.
    s.disk.put(NEW_PATH, ivan_new_cert(), now(), NEW_PASSWORD);
    let r = stage(&s, IVAN, NEW_PATH).await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::Key(_)))),
        "{r:?}"
    );

    // Not a cashier of the register.
    put_new_key(&s);
    let r = stage(&s, "3333333333", NEW_PATH).await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::NotACashierHere))),
        "{r:?}"
    );

    assert_eq!(in_force().await, before);
    assert!(ops_repo::staged_key(s.app.db_secure(), before.id)
        .await
        .unwrap()
        .is_none());
    assert!(audits(&s.app)
        .await
        .iter()
        .all(|(e, _)| e != cashier_keys::events::STAGED));
}

// ── at a shift open ────────────────────────────────────────────────────────

/// The shift-open check for IVAN against the registry in force.
async fn at_open(s: &Stand) -> OpenerKey {
    let registry = s.live.current();
    let binding = registry.get(FN).unwrap();
    opener_key_at_shift_open(&s.app, s.disk.as_ref(), binding, FN, IVAN, now()).await
}

#[tokio::test]
async fn at_his_shift_open_a_due_key_is_switched_before_anything_is_signed() {
    let s = stand().await;
    put_new_key(&s);
    open_shift_by(&s.app, IVAN).await;
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    // His shift is open: the old key is the one in force.
    assert_eq!(at_open(&s).await, OpenerKey::Current);

    // Closed, and before the watch loop's pass he opens the next one: the switch is made
    // here, and the shift is NOT opened with the old key the registry still holds.
    close_shift(&s.app).await;
    assert_eq!(at_open(&s).await, OpenerKey::Changing);
    assert_eq!(active_row(&s.app, IVAN).await.key_path, NEW_PATH);
    // Once the registry has taken it, the shift opens with the new key.
    reload(&s).await;
    assert_eq!(at_open(&s).await, OpenerKey::Current);
    let registry = s.live.current();
    let binding = registry.get(FN).unwrap();
    assert_eq!(
        binding.signer_for(Some(IVAN)).unwrap().session.cert_der(),
        ivan_new_cert().as_slice()
    );
}

#[tokio::test]
async fn at_his_shift_open_a_staged_key_that_does_not_load_leaves_the_old_key_working() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    s.disk.remove(NEW_PATH);
    let registry = s.live.current();
    let binding = registry.get(FN).unwrap();
    assert_eq!(
        opener_key_at_shift_open(&s.app, s.disk.as_ref(), binding, FN, IVAN, now()).await,
        OpenerKey::Current
    );
    assert_eq!(active_row(&s.app, IVAN).await.key_path, old_path(IVAN));
}

// ── removal ────────────────────────────────────────────────────────────────

async fn remove(s: &Stand, inn: &str) -> Result<cashier_keys::Removed, ChangeError> {
    cashier_keys::remove_cashier(
        s.app.db(),
        s.app.db_secure(),
        FN,
        inn,
        Lease::Take(&s.app),
        None,
    )
    .await
}

#[tokio::test]
async fn a_cashier_with_his_shift_open_or_the_last_one_is_not_removed() {
    let s = stand().await;
    open_shift_by(&s.app, PETRO).await;
    let r = remove(&s, PETRO).await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::OpenShift { ref fiscal_number })) if fiscal_number == FN),
        "{r:?}"
    );
    assert!(r.unwrap_err_display().contains(FN));
    close_shift(&s.app).await;

    // Another cashier's shift does not hold a removal.
    open_shift_by(&s.app, IVAN).await;
    let r = remove(&s, PETRO).await.expect("removed");
    assert_eq!(r.new_primary, None);
    // IVAN is now the last cashier: refused, his shift closed or not.
    close_shift(&s.app).await;
    let r = remove(&s, IVAN).await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::LastCashier { .. }))),
        "{r:?}"
    );
    let r = remove(&s, PETRO).await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::NotACashierHere))),
        "{r:?}"
    );
}

#[tokio::test]
async fn the_primary_removed_the_next_cashier_becomes_primary_and_a_removed_cashier_is_refused() {
    let s = stand().await;
    open_shift_by(&s.app, PETRO).await;
    let r = remove(&s, IVAN)
        .await
        .expect("removed while another cashier's shift is open");
    assert_eq!(r.new_primary.as_deref(), Some(PETRO));
    assert!(active_row(&s.app, PETRO).await.is_primary);
    assert!(ops_repo::find_active_operator(s.app.db_secure(), FN, IVAN)
        .await
        .unwrap()
        .is_none());
    let rows = audits(&s.app).await;
    assert!(rows
        .iter()
        .any(|(e, p)| e == cashier_keys::events::REMOVED
            && p.contains("\"new_primary\":\"2222222222\"")));

    // The registry still holds him while the shift is open, but he cannot open a shift.
    reload(&s).await;
    let registry = s.live.current();
    let binding = registry.get(FN).unwrap();
    assert!(binding.signer_for(Some(IVAN)).is_ok());
    assert_eq!(
        opener_key_at_shift_open(&s.app, s.disk.as_ref(), binding, FN, IVAN, now()).await,
        OpenerKey::NotRegistered
    );
    // Closed: his key is unloaded, his requests get CASHIER_NOT_REGISTERED.
    close_shift(&s.app).await;
    reload(&s).await;
    let registry = s.live.current();
    let binding = registry.get(FN).unwrap();
    assert_eq!(
        binding.signer_for(Some(IVAN)).err(),
        Some(SignerSelectError::CashierNotRegistered)
    );
    assert_eq!(binding.primary_operator_id(), PETRO);
}

trait ErrDisplay {
    fn unwrap_err_display(self) -> String;
}

impl<T: std::fmt::Debug> ErrDisplay for Result<T, ChangeError> {
    fn unwrap_err_display(self) -> String {
        match self.unwrap_err() {
            ChangeError::Refused(r) => r.to_string(),
            ChangeError::Infra(s) => s,
        }
    }
}

// ── the command line's words ───────────────────────────────────────────────

#[test]
fn the_command_line_says_the_key_must_be_registered_at_the_tax_service() {
    let report = cashier_keys::RenewReport {
        staged: cashier_keys::Staged {
            fiscal_number: FN.into(),
            cert_der: Vec::new(),
            valid_to: None,
        },
        switch: Some(SwitchOutcome::Waiting),
    };
    let (out, notes) = cashier_keys::renew_report_lines(&report);
    assert!(out.starts_with("ADMIN_OPERATOR_NEXT_KEY_STAGED OK fiscal_number=4000000001"));
    assert!(out.ends_with("switched=after-shift-close"), "{out}");
    assert!(notes[0].contains("5-ПРРО"), "{notes:?}");
}

// ── the register's primary ─────────────────────────────────────────────────

async fn make_primary(s: &Stand, inn: &str) -> Result<PrimaryOutcome, ChangeError> {
    cashier_keys::set_primary(
        s.app.db(),
        s.app.db_secure(),
        FN,
        inn,
        Lease::Take(&s.app),
        false,
        None,
    )
    .await
}

async fn primary_in_db(s: &Stand) -> String {
    ops_repo::find_by_fiscal_number(s.app.db_secure(), FN)
        .await
        .unwrap()
        .expect("a primary")
        .operator_id
}

fn primary_in_force(s: &Stand) -> String {
    s.live
        .current()
        .get(FN)
        .unwrap()
        .primary_operator_id()
        .to_string()
}

async fn events_of(s: &Stand) -> Vec<String> {
    audits(&s.app).await.into_iter().map(|(e, _)| e).collect()
}

#[tokio::test]
async fn with_no_open_shift_the_primary_changes_at_once() {
    let s = stand().await;
    assert_eq!(
        make_primary(&s, PETRO).await.unwrap(),
        PrimaryOutcome::Changed {
            previous: IVAN.into()
        }
    );
    assert_eq!(primary_in_db(&s).await, PETRO);
    assert!(!active_row(&s.app, IVAN).await.is_primary);
    reload(&s).await;
    assert_eq!(primary_in_force(&s), PETRO);
    assert!(events_of(&s)
        .await
        .contains(&cashier_keys::primary_events::CHANGED.to_string()));
}

#[tokio::test]
async fn with_a_shift_open_the_primary_change_is_staged_and_applied_after_the_close() {
    let s = stand().await;
    open_shift_by(&s.app, IVAN).await;
    assert_eq!(
        make_primary(&s, PETRO).await.unwrap(),
        PrimaryOutcome::Staged
    );
    assert_eq!(primary_in_db(&s).await, IVAN, "not while the shift is open");
    assert_eq!(
        ops_repo::staged_primary(s.app.db_secure(), FN)
            .await
            .unwrap()
            .map(|(_, op)| op),
        Some(PETRO.to_string())
    );
    // The watch's pass leaves it while the shift is open.
    let mut tried = HashMap::new();
    let n = cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, Duration::ZERO).await;
    assert_eq!(n, 0);
    assert_eq!(primary_in_db(&s).await, IVAN);
    reload(&s).await;
    assert_eq!(primary_in_force(&s), IVAN);

    close_shift(&s.app).await;
    let n = cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, Duration::ZERO).await;
    assert_eq!(n, 1);
    assert_eq!(primary_in_db(&s).await, PETRO);
    assert!(ops_repo::staged_primary(s.app.db_secure(), FN)
        .await
        .unwrap()
        .is_none());
    reload(&s).await;
    assert_eq!(primary_in_force(&s), PETRO);
    let events = events_of(&s).await;
    assert!(events.ends_with(&[
        cashier_keys::primary_events::STAGED.to_string(),
        cashier_keys::primary_events::CHANGED.to_string()
    ]));
}

#[tokio::test]
async fn a_staged_primary_change_can_be_cancelled() {
    let s = stand().await;
    open_shift_by(&s.app, IVAN).await;
    assert_eq!(
        make_primary(&s, PETRO).await.unwrap(),
        PrimaryOutcome::Staged
    );
    let cancel = || {
        cashier_keys::cancel_primary_change(
            s.app.db(),
            s.app.db_secure(),
            FN,
            Lease::Take(&s.app),
            None,
        )
    };
    assert!(cancel().await.unwrap());
    assert!(!cancel().await.unwrap(), "nothing staged any more");
    close_shift(&s.app).await;
    let mut tried = HashMap::new();
    cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, Duration::ZERO).await;
    assert_eq!(primary_in_db(&s).await, IVAN);
    let events = events_of(&s).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| *e == cashier_keys::primary_events::CANCELLED)
            .count(),
        1
    );
    assert!(!events.contains(&cashier_keys::primary_events::CHANGED.to_string()));
}

#[tokio::test]
async fn the_primary_change_refuses_an_unknown_register_a_stranger_and_the_primary_himself() {
    let s = stand().await;
    let r = cashier_keys::set_primary(
        s.app.db(),
        s.app.db_secure(),
        "4000000099",
        PETRO,
        Lease::Take(&s.app),
        false,
        None,
    )
    .await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::RegisterUnknown))),
        "{r:?}"
    );
    let r = make_primary(&s, "3333333333").await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::NotACashierHere))),
        "{r:?}"
    );
    let r = make_primary(&s, IVAN).await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::AlreadyPrimary))),
        "{r:?}"
    );
    assert!(r.unwrap_err_display().contains("primary already"));
    assert_eq!(primary_in_db(&s).await, IVAN);
    assert!(ops_repo::staged_primary(s.app.db_secure(), FN)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn at_a_shift_open_a_staged_primary_is_applied_and_the_shift_waits_for_the_registry() {
    let s = stand().await;
    open_shift_by(&s.app, IVAN).await;
    assert_eq!(
        make_primary(&s, PETRO).await.unwrap(),
        PrimaryOutcome::Staged
    );
    close_shift(&s.app).await;
    // Before the watch's pass, the next shift open: applied here, and not opened under the
    // primary the registry still holds.
    assert_eq!(at_open(&s).await, OpenerKey::Changing);
    assert_eq!(primary_in_db(&s).await, PETRO);
    reload(&s).await;
    assert_eq!(at_open(&s).await, OpenerKey::Current);
}

#[test]
fn the_command_line_says_when_the_primary_changes() {
    let line = |r| cashier_keys::primary_report_line(FN, &r);
    assert!(
        line(cashier_keys::PrimaryReport::Staged { shift_open: true })
            .ends_with("applied=after-shift-close")
    );
    assert!(line(cashier_keys::PrimaryReport::Changed {
        previous: IVAN.into()
    })
    .contains("applied=now previous=1111111111"));
}

// ── teeth (mutation survivors of PR #492) ──────────────────────────────────

fn loads(s: &Stand) -> usize {
    s.disk.loads.load(std::sync::atomic::Ordering::SeqCst)
}

/// Invariant #2: a removal and a switch run under the register's write lease — while a
/// request of the register holds it, they wait, and change nothing.
#[tokio::test]
async fn a_removal_and_a_switch_wait_for_the_registers_write_lease() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let old = active_row(&s.app, IVAN).await;

    let gate = s.app.acquire_fn_gate(FN).await;
    let blocked = tokio::time::timeout(Duration::from_millis(300), remove(&s, PETRO)).await;
    assert!(blocked.is_err(), "the removal must wait for the lease");
    let blocked = tokio::time::timeout(Duration::from_millis(300), switch(&s, IVAN, now())).await;
    assert!(blocked.is_err(), "the switch must wait for the lease");
    assert_eq!(
        active_row(&s.app, IVAN).await.id,
        old.id,
        "nothing switched"
    );
    active_row(&s.app, PETRO).await;
    drop(gate);

    remove(&s, PETRO)
        .await
        .expect("removed once the lease is free");
    assert!(matches!(
        switch(&s, IVAN, now()).await,
        SwitchOutcome::Switched { .. }
    ));
}

/// The staged key's dates are stored as RFC 3339 UTC — what the page and the audit show.
#[tokio::test]
async fn the_staged_keys_dates_are_stored_as_rfc3339() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let row = active_row(&s.app, IVAN).await;
    let k = ops_repo::staged_key(s.app.db_secure(), row.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(k.staged_at, "2026-12-12T10:00:00Z");
    assert_eq!(k.valid_to.as_deref(), Some("2027-12-12T10:00:00Z"));
}

/// A password of blanks is no password: refused before the key is even opened.
#[tokio::test]
async fn a_blank_password_is_refused_before_the_key_is_opened() {
    let s = stand().await;
    put_new_key(&s);
    let before = loads(&s);
    let r = cashier_keys::stage_next_key(
        s.app.db(),
        s.app.db_secure(),
        s.disk.as_ref(),
        RenewInput {
            fiscal_number: FN.into(),
            operator_id: IVAN.into(),
            key_path: NEW_PATH.into(),
            password: Zeroizing::new(b"   ".to_vec()),
        },
        now(),
        None,
    )
    .await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::EmptyPassword))),
        "{r:?}"
    );
    assert_eq!(loads(&s), before, "no key opened");
}

/// A staged file replaced by ANOTHER person's key before the switch: not switched, and the
/// reason says whose it is.
#[tokio::test]
async fn a_staged_file_replaced_by_another_persons_key_is_not_switched_to() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let old = active_row(&s.app, IVAN).await;
    s.disk.put(
        NEW_PATH,
        cert(Some(&tin(PETRO)), 5),
        now() + chrono::Duration::days(365),
        NEW_PASSWORD,
    );
    assert_eq!(
        switch(&s, IVAN, now()).await,
        SwitchOutcome::KeyFailed {
            problem: "AnotherPerson".into()
        }
    );
    assert_eq!(active_row(&s.app, IVAN).await.id, old.id);
}

/// A key that failed is not re-opened at every tick: only once the retry time has passed.
#[tokio::test]
async fn a_failed_staged_key_is_retried_only_after_the_retry_time() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    s.disk.remove(NEW_PATH);
    let hour = Duration::from_secs(3600);
    let mut tried = HashMap::new();
    cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, hour).await;
    let after_first = loads(&s);
    cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, hour).await;
    assert_eq!(
        loads(&s),
        after_first,
        "not re-opened within the retry time"
    );
    cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, Duration::ZERO).await;
    assert!(loads(&s) > after_first, "re-opened once it has passed");
}

/// A key that did NOT fail (it waited for his shift) is switched at the next pass after the
/// close, however recently it was looked at.
#[tokio::test]
async fn a_staged_key_that_only_waited_is_switched_at_the_next_pass() {
    let s = stand().await;
    put_new_key(&s);
    open_shift_by(&s.app, IVAN).await;
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let hour = Duration::from_secs(3600);
    let mut tried = HashMap::new();
    assert_eq!(
        cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, hour).await,
        0
    );
    close_shift(&s.app).await;
    assert_eq!(
        cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, hour).await,
        1
    );
    assert_eq!(active_row(&s.app, IVAN).await.key_path, NEW_PATH);
}

/// The repository says whether it changed a row.
#[tokio::test]
async fn the_repository_reports_whether_a_problem_or_a_staged_primary_was_there() {
    let s = stand().await;
    let row = active_row(&s.app, IVAN).await;
    assert!(
        !ops_repo::set_next_problem(s.app.db_secure(), row.id, Some("x"))
            .await
            .unwrap(),
        "nothing staged: nothing to mark"
    );
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    assert!(
        ops_repo::set_next_problem(s.app.db_secure(), row.id, Some("x"))
            .await
            .unwrap()
    );

    assert!(
        !ops_repo::cancel_staged_primary(s.app.db_secure(), FN)
            .await
            .unwrap(),
        "nothing staged: nothing cancelled"
    );
    let petro = active_row(&s.app, PETRO).await;
    assert!(ops_repo::stage_primary(s.app.db_secure(), FN, petro.id)
        .await
        .unwrap());
    assert!(ops_repo::cancel_staged_primary(s.app.db_secure(), FN)
        .await
        .unwrap());
}

/// The two `Debug` impls keep the password (and the cashier's tax number) out of logs, and
/// still say what the value is.
#[test]
fn debug_output_hides_the_password_and_shows_the_rest() {
    // A path without the cashier's number in it.
    const PATH: &str = "/keys/renewed.jks";
    let input = RenewInput {
        fiscal_number: FN.into(),
        operator_id: IVAN.into(),
        key_path: PATH.into(),
        password: Zeroizing::new(b"PLANTED-SECRET".to_vec()),
    };
    let text = format!("{input:?}");
    assert!(text.contains(FN) && text.contains(PATH), "{text}");
    assert!(
        !text.contains("PLANTED-SECRET") && !text.contains(IVAN),
        "{text}"
    );

    let staged = ops_repo::StagedKey {
        key_path: NEW_PATH.into(),
        key_pass_enc: b"PLANTED-SECRET".to_vec(),
        staged_at: "2026-12-12T10:00:00Z".into(),
        valid_to: None,
        problem: Some("FileNotFound".into()),
    };
    let text = format!("{staged:?}");
    assert!(
        text.contains(NEW_PATH) && text.contains("FileNotFound"),
        "{text}"
    );
    // Neither the text nor the byte list of the encoded password.
    let bytes = format!("{:?}", b"PLANTED-SECRET".to_vec());
    assert!(
        !text.contains("PLANTED-SECRET") && !text.contains(&bytes[1..10]),
        "{text}"
    );
}
