//! Teeth of `prro::cashier_keys` (a cashier's key renewed, a cashier removed, the primary
//! changed) and of its repository (`operators`): what the mutation diff gate of PR #492 showed
//! no test noticing. Each test says what a cashier, the operator or an auditor sees:
//!
//! * when the staged key was staged and until when it is valid (the row, the audit rows, the
//!   problem text of an expired key);
//! * a password of blanks is no password;
//! * a key found, at the switch, to be ANOTHER person's says so (not "no tax number");
//! * the switch and the removal wait for the register's write lease (invariant #2): a shift
//!   the write path opens meanwhile keeps the cashier's old key / keeps the cashier;
//! * the service's watch retries a failed key only after its delay, and never holds back a key
//!   that did not fail;
//! * the password / the cashier stay out of `Debug`;
//! * cancelling a primary change nobody staged cancels nothing;
//! * a staged primary promoted by the removal of the primary is no longer staged.
//!
//! The keys are stand-ins, as in `cashier_key_renewal.rs`: a loader over a map of paths whose
//! certificates are minimal DER structures carrying only the subject.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use prro::cashier_keys::{self, ChangeError, Lease, Refusal, RenewInput, SwitchOutcome};
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::{node_state, operators as ops_repo};
use prro::runtime::bindings::{KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::registry_reload::RETRY_FAILED_SWITCH_AFTER;
use prro::services::write_path::stage_sign::SigningContext;
use prro::App;
use zeroize::Zeroizing;

const FN: &str = "4000000001";
/// The primary cashier, and another one.
const IVAN: &str = "1111111111";
const PETRO: &str = "2222222222";
const PASSWORD: &[u8] = b"secret1";
const NEW_PASSWORD: &[u8] = b"new secret";
const NEW_PATH: &str = "/keys/1111111111-new.jks";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-12T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

/// `now()` and a year on, as the gateway writes them.
const NOW_TEXT: &str = "2026-12-12T10:00:00Z";
const IN_A_YEAR_TEXT: &str = "2027-12-12T10:00:00Z";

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

fn ivan_new_cert() -> Vec<u8> {
    cert(Some(&tin(IVAN)), 2)
}

// ── a loader over a map of paths ───────────────────────────────────────────

/// One key file: its certificate, its end of validity and the password that opens it.
type KeyFile = (Vec<u8>, DateTime<Utc>, Vec<u8>);

#[derive(Default)]
struct Disk {
    files: Mutex<HashMap<String, KeyFile>>,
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
}

fn old_path(inn: &str) -> String {
    format!("/keys/{inn}-old.jks")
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

/// `FN` with IVAN (primary) and PETRO, its shift closed.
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
    Stand {
        _dir: dir,
        app,
        disk,
    }
}

fn uuid_like() -> Vec<u8> {
    use std::sync::atomic::{AtomicU8, Ordering};
    static NEXT: AtomicU8 = AtomicU8::new(1);
    let mut id = vec![0u8; 16];
    id[15] = NEXT.fetch_add(1, Ordering::SeqCst);
    id
}

/// A shift of `inn` open on `FN` (the shift row and the register's state) — what the write
/// path writes when it opens his shift.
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

/// `(event_type, severity, payload)` of the operator audit rows, in order.
async fn audits(app: &App) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT event_type, severity, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE entity_type = 'operator' ORDER BY audit_id",
    )
    .fetch_all(app.db())
    .await
    .unwrap()
}

fn payload_of(rows: &[(String, String, String)], event: &str) -> Vec<serde_json::Value> {
    rows.iter()
        .filter(|(e, _, _)| e == event)
        .map(|(_, _, p)| serde_json::from_str(p).unwrap())
        .collect()
}

async fn stage_with(
    s: &Stand,
    inn: &str,
    path: &str,
    password: &[u8],
) -> Result<cashier_keys::Staged, ChangeError> {
    cashier_keys::stage_next_key(
        s.app.db(),
        s.app.db_secure(),
        s.disk.as_ref(),
        RenewInput {
            fiscal_number: FN.into(),
            operator_id: inn.into(),
            key_path: path.into(),
            password: Zeroizing::new(password.to_vec()),
        },
        now(),
        None,
    )
    .await
}

async fn stage(s: &Stand, inn: &str, path: &str) -> Result<cashier_keys::Staged, ChangeError> {
    stage_with(s, inn, path, NEW_PASSWORD).await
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

async fn staged_of(s: &Stand, inn: &str) -> Option<ops_repo::StagedKey> {
    let row = active_row(&s.app, inn).await;
    ops_repo::staged_key(s.app.db_secure(), row.id)
        .await
        .unwrap()
}

// ── when, and until when ───────────────────────────────────────────────────

/// The staged key's row and the audit rows say when it was staged and until when it is
/// valid — the cashier page shows "дійсний до …" from that date, the auditor reads it.
#[tokio::test]
async fn the_staged_key_records_when_it_was_staged_and_until_when_it_is_valid() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");

    let staged = staged_of(&s, IVAN).await.expect("staged on his row");
    assert_eq!(staged.staged_at, NOW_TEXT);
    assert_eq!(staged.valid_to.as_deref(), Some(IN_A_YEAR_TEXT));

    assert!(matches!(
        switch(&s, IVAN, now()).await,
        SwitchOutcome::Switched { .. }
    ));
    let rows = audits(&s.app).await;
    for event in [cashier_keys::events::STAGED, cashier_keys::events::SWITCHED] {
        let payloads = payload_of(&rows, event);
        assert_eq!(payloads.len(), 1, "{event}: {rows:?}");
        assert_eq!(
            payloads[0]["valid_to"], IN_A_YEAR_TEXT,
            "{event}: {}",
            payloads[0]
        );
    }
}

// ── the password ───────────────────────────────────────────────────────────

/// A password of blanks is no password: refused as such, even when a key file would open
/// with it; nothing staged, nothing audited.
#[tokio::test]
async fn a_password_of_blanks_is_refused_as_no_password_and_nothing_is_staged() {
    let s = stand().await;
    s.disk.put(
        NEW_PATH,
        ivan_new_cert(),
        now() + chrono::Duration::days(365),
        b"   ",
    );
    let r = stage_with(&s, IVAN, NEW_PATH, b"   ").await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::EmptyPassword))),
        "{r:?}"
    );
    assert!(staged_of(&s, IVAN).await.is_none());
    assert!(audits(&s.app)
        .await
        .iter()
        .all(|(e, _, _)| e != cashier_keys::events::STAGED));
}

// ── whose key, at the switch ───────────────────────────────────────────────

/// The staged file was replaced after staging: at the switch it holds ANOTHER person's key.
/// Nothing is switched, the old key keeps signing, and the row, the Critical audit row and the
/// switch's outcome say "another person" — not "no tax number" (a different fault, a
/// different remedy). A key naming nobody, and an expired one, each say their own reason.
#[tokio::test]
async fn a_staged_key_found_to_be_another_persons_at_the_switch_is_refused_as_such() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let old = active_row(&s.app, IVAN).await;

    s.disk.put(
        NEW_PATH,
        cert(Some(&tin(PETRO)), 3),
        now() + chrono::Duration::days(365),
        NEW_PASSWORD,
    );
    assert_eq!(
        switch(&s, IVAN, now()).await,
        SwitchOutcome::KeyFailed {
            problem: "AnotherPerson".into()
        }
    );
    assert_eq!(active_row(&s.app, IVAN).await.id, old.id, "not switched");
    assert_eq!(
        staged_of(&s, IVAN).await.unwrap().problem.as_deref(),
        Some("AnotherPerson")
    );
    let rows = audits(&s.app).await;
    let failed: Vec<_> = rows
        .iter()
        .filter(|(e, _, _)| e == cashier_keys::events::SWITCH_FAILED)
        .collect();
    assert_eq!(failed.len(), 1, "{rows:?}");
    assert_eq!(failed[0].1, "CRITICAL", "{rows:?}");
    let payload: serde_json::Value = serde_json::from_str(&failed[0].2).unwrap();
    assert_eq!(payload["problem"], "AnotherPerson", "{payload}");
    assert_eq!(payload["operator_id"], IVAN, "{payload}");

    // A certificate that names nobody: its own reason.
    s.disk.put(
        NEW_PATH,
        cert(None, 4),
        now() + chrono::Duration::days(365),
        NEW_PASSWORD,
    );
    assert_eq!(
        switch(&s, IVAN, now()).await,
        SwitchOutcome::KeyFailed {
            problem: "PersonUnknown".into()
        }
    );

    // His own new key again, but expired by the time of the switch: the date it expired.
    put_new_key(&s);
    assert_eq!(
        switch(&s, IVAN, now() + chrono::Duration::days(400)).await,
        SwitchOutcome::KeyFailed {
            problem: format!("Expired {IN_A_YEAR_TEXT}")
        }
    );
    assert_eq!(active_row(&s.app, IVAN).await.id, old.id, "never switched");
}

// ── the register's write lease (invariant #2) ──────────────────────────────

/// How long a call is given to show that it does not finish while the lease is held.
const WHILE_HELD: Duration = Duration::from_millis(700);

/// The write path holds the register's lease and, under it, opens IVAN's shift. A switch
/// asked for meanwhile does not flip his key under the write path's feet: it waits for the
/// lease, then sees his shift open and leaves the old key to sign it.
#[tokio::test]
async fn a_switch_waits_for_the_registers_write_lease_and_a_shift_opened_under_it_keeps_the_old_key(
) {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let old = active_row(&s.app, IVAN).await;

    let lease = s.app.acquire_fn_gate(FN).await;
    let switching = cashier_keys::switch_if_due(
        s.app.db(),
        s.app.db_secure(),
        s.disk.as_ref(),
        FN,
        IVAN,
        now(),
        Lease::Take(&s.app),
        None,
    );
    tokio::pin!(switching);
    let early = tokio::time::timeout(WHILE_HELD, &mut switching).await;
    assert!(
        early.is_err(),
        "the switch must wait for the register's lease, it came to {early:?}"
    );
    assert_eq!(
        active_row(&s.app, IVAN).await.id,
        old.id,
        "nothing flipped under the write path"
    );

    // The write path opens his shift, under its lease, and lets go.
    open_shift_by(&s.app, IVAN).await;
    drop(lease);
    assert_eq!(switching.await.unwrap(), SwitchOutcome::Waiting);
    let in_force = active_row(&s.app, IVAN).await;
    assert_eq!(in_force.id, old.id, "his shift's key stays");
    assert_eq!(in_force.key_path, old_path(IVAN));
}

/// The same for a removal: while the write path holds the lease and opens PETRO's shift, the
/// removal waits, then refuses — his shift is not orphaned.
#[tokio::test]
async fn a_removal_waits_for_the_registers_write_lease_and_a_shift_opened_under_it_keeps_the_cashier(
) {
    let s = stand().await;
    let lease = s.app.acquire_fn_gate(FN).await;
    let removing = cashier_keys::remove_cashier(
        s.app.db(),
        s.app.db_secure(),
        FN,
        PETRO,
        Lease::Take(&s.app),
        None,
    );
    tokio::pin!(removing);
    let early = tokio::time::timeout(WHILE_HELD, &mut removing).await;
    assert!(
        early.is_err(),
        "the removal must wait for the register's lease, it came to {early:?}"
    );
    open_shift_by(&s.app, PETRO).await;
    drop(lease);
    let r = removing.await;
    assert!(
        matches!(r, Err(ChangeError::Refused(Refusal::OpenShift { .. }))),
        "{r:?}"
    );
    assert!(active_row(&s.app, PETRO).await.is_active);
}

// ── the service's watch: when a failed key is tried again ──────────────────

/// A staged key that failed (its file gone) is not re-read at every pass of the service's
/// watch: within the retry delay it is left alone even though the file is back; after the
/// delay it is tried again and switched.
#[tokio::test]
async fn the_watch_retries_a_failed_key_only_after_the_retry_delay() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    s.disk.remove(NEW_PATH);
    let mut tried = HashMap::new();

    let n = cashier_keys::switch_all_due(
        &s.app,
        s.disk.as_ref(),
        &mut tried,
        RETRY_FAILED_SWITCH_AFTER,
    )
    .await;
    assert_eq!(n, 0);
    assert_eq!(
        staged_of(&s, IVAN).await.unwrap().problem.as_deref(),
        Some("FileNotFound")
    );

    // The file is back, but the delay has not passed: not tried again yet.
    put_new_key(&s);
    let n = cashier_keys::switch_all_due(
        &s.app,
        s.disk.as_ref(),
        &mut tried,
        RETRY_FAILED_SWITCH_AFTER,
    )
    .await;
    assert_eq!(n, 0, "tried again within the retry delay");
    assert_eq!(active_row(&s.app, IVAN).await.key_path, old_path(IVAN));

    // The delay has passed (a zero delay: any time since the last try is enough).
    let n = cashier_keys::switch_all_due(&s.app, s.disk.as_ref(), &mut tried, Duration::ZERO).await;
    assert_eq!(n, 1, "not tried again after the retry delay");
    assert_eq!(active_row(&s.app, IVAN).await.key_path, NEW_PATH);
}

/// A key that did not fail — it waited for the cashier's shift to close — is switched at the
/// watch's first pass after the close, with the service's real retry delay: the delay is for
/// failed keys only.
#[tokio::test]
async fn a_key_that_waited_for_the_shift_close_is_switched_at_the_next_pass_not_after_the_delay() {
    let s = stand().await;
    put_new_key(&s);
    open_shift_by(&s.app, IVAN).await;
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let mut tried = HashMap::new();

    let n = cashier_keys::switch_all_due(
        &s.app,
        s.disk.as_ref(),
        &mut tried,
        RETRY_FAILED_SWITCH_AFTER,
    )
    .await;
    assert_eq!(n, 0, "his shift is open");

    close_shift(&s.app).await;
    let n = cashier_keys::switch_all_due(
        &s.app,
        s.disk.as_ref(),
        &mut tried,
        RETRY_FAILED_SWITCH_AFTER,
    )
    .await;
    assert_eq!(n, 1, "held back by the retry delay");
    assert_eq!(active_row(&s.app, IVAN).await.key_path, NEW_PATH);
}

// ── secrets out of Debug ───────────────────────────────────────────────────

/// What a renewal is given may end up in a `{:?}` (a log line, a panic message): the
/// password and the cashier's tax number are not in it, the type and the register are.
#[test]
fn the_renewal_input_shows_neither_the_password_nor_the_cashier_in_debug() {
    let input = RenewInput {
        fiscal_number: FN.into(),
        operator_id: IVAN.into(),
        key_path: "/keys/next.jks".into(),
        password: Zeroizing::new(b"Pa55-w0rd-77".to_vec()),
    };
    let shown = format!("{input:?}");
    assert!(shown.starts_with("RenewInput"), "{shown}");
    assert!(shown.contains(FN), "{shown}");
    assert!(shown.contains("/keys/next.jks"), "{shown}");
    assert!(shown.contains("<redacted>"), "{shown}");
    assert!(!shown.contains(IVAN), "{shown}");
    assert!(!shown.contains("Pa55-w0rd-77"), "{shown}");
    // Nor the password's bytes as a list.
    let bytes = format!("{:?}", b"Pa55-w0rd-77".to_vec());
    assert!(!shown.contains(&bytes[1..bytes.len() - 1]), "{shown}");
}

/// A staged key read back carries its password under a reversible encoding: `{:?}` shows the
/// type, the path and the dates, never the encoded password.
#[tokio::test]
async fn a_staged_key_shows_no_password_in_debug() {
    let s = stand().await;
    put_new_key(&s);
    stage(&s, IVAN, NEW_PATH).await.expect("staged");
    let staged = staged_of(&s, IVAN).await.expect("staged");
    let shown = format!("{staged:?}");
    assert!(shown.starts_with("StagedKey"), "{shown}");
    assert!(shown.contains(NEW_PATH), "{shown}");
    assert!(shown.contains("<redacted>"), "{shown}");
    let enc = format!("{:?}", staged.key_pass_enc);
    assert!(!shown.contains(&enc[1..enc.len() - 1]), "{shown}");
    assert!(!shown.contains("new secret"), "{shown}");
}

// ── the primary change ─────────────────────────────────────────────────────

const OLHA: &str = "3333333333";

/// PETRO was staged to become the primary; the primary IVAN was removed and PETRO became the
/// primary from that staged change. Removed in his turn, he hands the register to the
/// remaining cashier — the change once staged for him does not name him again.
#[tokio::test]
async fn a_primary_who_came_from_a_staged_change_is_removed_and_the_remaining_cashier_takes_over() {
    let s = stand().await;
    add(&s.app, &s.disk, OLHA, 5).await;
    let staged = cashier_keys::set_primary(
        s.app.db(),
        s.app.db_secure(),
        FN,
        PETRO,
        Lease::Take(&s.app),
        true,
        None,
    )
    .await
    .unwrap();
    assert_eq!(staged, cashier_keys::PrimaryOutcome::Staged);
    let remove = |inn: &'static str| {
        cashier_keys::remove_cashier(
            s.app.db(),
            s.app.db_secure(),
            FN,
            inn,
            Lease::Take(&s.app),
            None,
        )
    };
    let r = remove(IVAN).await.expect("the primary removed");
    assert_eq!(r.new_primary.as_deref(), Some(PETRO), "the staged one");

    let r = remove(PETRO).await;
    assert!(
        matches!(&r, Ok(removed) if removed.new_primary.as_deref() == Some(OLHA)),
        "{r:?}"
    );
    let olha = active_row(&s.app, OLHA).await;
    assert!(olha.is_primary);
    assert!(ops_repo::find_active_operator(s.app.db_secure(), FN, PETRO)
        .await
        .unwrap()
        .is_none());
}

/// The `operator_id`s of `FN`'s active rows whose flag `column` is set, in row order.
async fn active_with(app: &App, column: &str) -> Vec<String> {
    sqlx::query_scalar(&format!(
        "SELECT operator_id FROM operators \
         WHERE fiscal_number = ? AND is_active = 1 AND {column} = 1 ORDER BY id"
    ))
    .bind(FN)
    .fetch_all(app.db_secure())
    .await
    .unwrap()
}

/// PETRO was staged to become the primary; the primary IVAN was removed and PETRO became the
/// primary from that staged change. The change is DONE (PRRO_GATE-0b3): no active cashier of
/// the register is still marked as its next primary, PETRO is its one primary, the service's
/// watch has nothing to apply, and cancelling "the change" cancels nothing and writes no
/// CANCELLED row.
#[tokio::test]
async fn a_staged_primary_promoted_by_the_removal_of_the_primary_is_no_longer_staged() {
    let s = stand().await;
    add(&s.app, &s.disk, OLHA, 5).await;
    let staged = cashier_keys::set_primary(
        s.app.db(),
        s.app.db_secure(),
        FN,
        PETRO,
        Lease::Take(&s.app),
        true,
        None,
    )
    .await
    .unwrap();
    assert_eq!(staged, cashier_keys::PrimaryOutcome::Staged);
    let r = cashier_keys::remove_cashier(
        s.app.db(),
        s.app.db_secure(),
        FN,
        IVAN,
        Lease::Take(&s.app),
        None,
    )
    .await
    .expect("the primary removed");
    assert_eq!(r.new_primary.as_deref(), Some(PETRO), "the staged one");

    assert_eq!(
        active_with(&s.app, "next_primary").await,
        Vec::<String>::new(),
        "an active cashier still marked as the next primary"
    );
    assert_eq!(
        active_with(&s.app, "is_primary").await,
        vec![PETRO.to_string()],
        "the promoted cashier is the one primary"
    );
    assert!(ops_repo::staged_primary(s.app.db_secure(), FN)
        .await
        .unwrap()
        .is_none());
    assert!(
        ops_repo::registers_with_staged_primary(s.app.db_secure())
            .await
            .unwrap()
            .is_empty(),
        "the service's watch has nothing to apply"
    );

    let cancelled = cashier_keys::cancel_primary_change(
        s.app.db(),
        s.app.db_secure(),
        FN,
        Lease::Take(&s.app),
        None,
    )
    .await
    .unwrap();
    assert!(!cancelled, "a change already made is not cancelled");
    let rows = audits(&s.app).await;
    assert_eq!(
        payload_of(&rows, cashier_keys::primary_events::STAGED).len(),
        1,
        "the audit rows are read"
    );
    assert!(payload_of(&rows, cashier_keys::primary_events::CANCELLED).is_empty());
}

/// Cancelling a primary change says whether one was staged: with none staged it cancels
/// nothing and says so (the command line's `was_staged=` and the CANCELLED audit row rest on
/// it when the service applied the change a moment before).
#[tokio::test]
async fn cancelling_a_primary_change_that_was_not_staged_cancels_nothing() {
    let s = stand().await;
    assert!(!ops_repo::cancel_staged_primary(s.app.db_secure(), FN)
        .await
        .unwrap());

    let petro = active_row(&s.app, PETRO).await;
    assert!(ops_repo::stage_primary(s.app.db_secure(), FN, petro.id)
        .await
        .unwrap());
    assert!(ops_repo::cancel_staged_primary(s.app.db_secure(), FN)
        .await
        .unwrap());
    assert!(!ops_repo::cancel_staged_primary(s.app.db_secure(), FN)
        .await
        .unwrap());
}
