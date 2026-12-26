//! Whose key a cashier is registered with (seen 2026-12-15 on the rehearsal stand: a cashier
//! registered months before under one tax number with a key issued to another person, and
//! nothing refused it). Where the key's certificate names its holder's tax number, the cashier
//! is registered only under THAT number. ONE check (`cashier_keys::key_holder_is_cashier`,
//! inside `admin::register_operator`), every entrance: the command line's
//! `prro admin add-operator` (the real binary) and the admin page's "Додати касира" here; a
//! migration tool through add-operator's outcome (`add_operator_outcome.rs`,
//! `a_key_issued_to_another_person_is_85_by_the_last_four_digits`). A certificate that names no tax
//! number registers as before.
//!
//! Real JKS key containers built by the harness, opened by the service's own loader; real
//! migrated databases.

mod admin_ui_common;
mod admin_ui_write_common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use admin_ui_common::{send, visible_text, Resp};
use admin_ui_write_common::*;
use axum::http::StatusCode;
use prro::admin::OPERATOR_KEY_OF_ANOTHER_PERSON;
use prro::admin_w4_z0::{add_fn, AddFnArgs};
use sqlx::SqlitePool;

const PASSWORD: &str = "Kv1t-Pass-90417";
/// The person the test certificate is issued to.
const HOLDER: &str = "2905117321";
/// Somebody else.
const SOMEONE_ELSE: &str = "3112407654";

// ── the key ────────────────────────────────────────────────────────────────────────────────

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

/// (header length, content length) of the DER element `der` starts with.
fn header_of(der: &[u8]) -> (usize, usize) {
    let first = der[1];
    if first < 0x80 {
        return (2, usize::from(first));
    }
    let n = usize::from(first & 0x7f);
    let len = der[2..2 + n]
        .iter()
        .fold(0usize, |acc, b| (acc << 8) | usize::from(*b));
    (2 + n, len)
}

/// The elements of the constructed DER element `der` (one whole element), each whole.
fn elements(der: &[u8]) -> Vec<Vec<u8>> {
    let (header, len) = header_of(der);
    let mut out = Vec::new();
    let mut at = header;
    while at < header + len {
        let (h, l) = header_of(&der[at..]);
        out.push(der[at..at + h + l].to_vec());
        at += h + l;
    }
    out
}

/// The harness's signing certificate ([`certificate_for`], whose template ended in 2023)
/// re-issued, as it were, until the end of 2049 — the command line opens a key against today's
/// clock — and, given `serial`, to a cashier whose subject `serialNumber` is `serial`
/// (`TINUA-<tax number>` names him); `None` keeps the template's subject, which names no tax
/// number. Nothing is signed again: the loader reads a certificate, it does not verify it.
fn certificate(serial: Option<&str>) -> Vec<u8> {
    let cert = certificate_for(&param_d());
    let parts = elements(&cert);
    // version, serial number, signature algorithm, issuer, VALIDITY, SUBJECT, key, extensions
    let mut tbs = elements(&parts[0]);
    tbs[4] = tlv(
        0x30,
        &[tlv(0x17, b"170714024000Z"), tlv(0x17, b"491231235959Z")].concat(),
    );
    if let Some(serial) = serial {
        let rdn = |oid: &[u8], value: &str| {
            tlv(
                0x31,
                &tlv(
                    0x30,
                    &[tlv(0x06, oid), tlv(0x0c, value.as_bytes())].concat(),
                ),
            )
        };
        tbs[5] = tlv(
            0x30,
            &[
                rdn(&[0x55, 0x04, 0x03], "Касир"),
                rdn(&[0x55, 0x04, 0x05], serial),
            ]
            .concat(),
        );
    }
    tlv(
        0x30,
        &[tlv(0x30, &tbs.concat()), parts[1].clone(), parts[2].clone()].concat(),
    )
}

/// A key container whose certificate is issued to the person with tax number `tin`.
fn key_issued_to(tin: &str) -> Vec<u8> {
    jks(
        &param_d(),
        PASSWORD,
        &[certificate(Some(&format!("TINUA-{tin}")))],
    )
}

/// A key container whose certificate names no tax number.
fn key_naming_nobody() -> Vec<u8> {
    jks(&param_d(), PASSWORD, &[certificate(None)])
}

/// The certificates the tests rely on say what the tests take them to say — else a
/// "registered" below would pass for a certificate that names nobody.
#[test]
fn the_test_certificates_name_whom_they_should() {
    let named = certificate(Some(&format!("TINUA-{HOLDER}")));
    assert_eq!(
        prro::cashier_keys::cert_person_tax_number(&named).as_deref(),
        Some(HOLDER)
    );
    assert_eq!(
        prro::cashier_keys::cert_person_tax_number(&certificate(None)),
        None
    );
}

// ── the command line: `prro admin add-operator` ────────────────────────────────────────────

fn prro(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the prro binary must start");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for prro")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A gateway in `dir` with register `FN_A`, set up by the binary; its config file.
fn gateway(dir: &Path) -> String {
    let p = |name: &str| dir.join(name).display().to_string().replace('\\', "/");
    let cfg = p("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
            p("main.db"),
            p("secure.db")
        ),
    )
    .unwrap();
    let out = prro(&["migrate", "--config", &cfg], "");
    assert!(out.status.success(), "{}", stderr(&out));
    let out = prro(
        &[
            "admin",
            "add-fn",
            "--config",
            &cfg,
            "--fn",
            FN_A,
            "--tax-number",
            "12345678",
            "--fiscal-mode",
            "test",
            "--org-name",
            "ТОВ Тест",
            "--point-name",
            "Магазин 1",
            "--org-address",
            "м. Київ",
        ],
        "",
    );
    assert!(out.status.success(), "{}", stderr(&out));
    cfg
}

/// `prro admin add-operator` of cashier `inn` with the key container `key`.
fn add_operator(dir: &Path, cfg: &str, inn: &str, key: &[u8]) -> Output {
    let key_path = dir.join("key.jks");
    std::fs::write(&key_path, key).unwrap();
    prro(
        &[
            "admin",
            "add-operator",
            "--config",
            cfg,
            "--inn",
            inn,
            "--name",
            "Касир",
            "--key-path",
            key_path.to_str().unwrap(),
            "--fn",
            FN_A,
        ],
        &format!("{PASSWORD}\n"),
    )
}

/// What the gateway in `dir` holds: its operators' tax numbers, and the audit rows of
/// registering one.
async fn written(dir: &Path) -> (Vec<String>, Vec<String>) {
    let secure = prro::db::open_secure_pool(&dir.join("secure.db"))
        .await
        .unwrap();
    let operators: Vec<String> =
        sqlx::query_scalar("SELECT operator_id FROM operators ORDER BY id")
            .fetch_all(&secure)
            .await
            .unwrap();
    secure.close().await;
    let main = prro::db::open_pool(&dir.join("main.db")).await.unwrap();
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM audit_log WHERE event_type LIKE 'ADMIN_OPERATOR%' \
         ORDER BY audit_id",
    )
    .fetch_all(&main)
    .await
    .unwrap();
    main.close().await;
    (operators, events)
}

const REGISTERED: [&str; 2] = [
    "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED",
    "ADMIN_OPERATOR_REGISTERED",
];

#[tokio::test]
async fn add_operator_refuses_a_key_issued_to_another_person_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = gateway(dir.path());

    let out = add_operator(dir.path(), &cfg, SOMEONE_ELSE, &key_issued_to(HOLDER));

    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(64), "{err}");
    assert!(
        err.contains(&format!(
            "admin: {OPERATOR_KEY_OF_ANOTHER_PERSON}: the key's certificate is issued to another \
             person (tax number …7321), not to this cashier (tax number …7654)"
        )),
        "the refusal, its code and both numbers by their last four digits: {err}"
    );
    assert!(
        err.contains("register the cashier under the certificate holder's tax number"),
        "what to do: {err}"
    );
    assert!(
        !err.contains(HOLDER) && !err.contains(SOMEONE_ELSE),
        "no full tax number: {err}"
    );
    assert!(!stdout(&out).contains("ADMIN_OPERATOR_REGISTERED"));
    assert_eq!(
        written(dir.path()).await,
        (Vec::<String>::new(), Vec::<String>::new()),
        "no operator, no audit row of a registration"
    );
}

#[tokio::test]
async fn add_operator_registers_the_key_under_its_holders_tax_number() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = gateway(dir.path());

    let out = add_operator(dir.path(), &cfg, HOLDER, &key_issued_to(HOLDER));

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("ADMIN_OPERATOR_REGISTERED OK"));
    let (operators, events) = written(dir.path()).await;
    assert_eq!(operators, [HOLDER]);
    assert_eq!(events, REGISTERED);
}

#[tokio::test]
async fn add_operator_registers_a_key_whose_certificate_names_no_tax_number_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = gateway(dir.path());

    let out = add_operator(dir.path(), &cfg, SOMEONE_ELSE, &key_naming_nobody());

    assert!(out.status.success(), "{}", stderr(&out));
    let (operators, events) = written(dir.path()).await;
    assert_eq!(operators, [SOMEONE_ELSE]);
    assert_eq!(events, REGISTERED);
}

// ── the admin page: "Додати касира" ────────────────────────────────────────────────────────

async fn add_register(main: &SqlitePool, secure: &SqlitePool) {
    let new = AddFnArgs {
        fiscal_number: FN_A.into(),
        tax_number: "12345678".into(),
        fiscal_mode: "test".into(),
        vat_payer_inn: None,
        org_name: None,
        point_name: None,
        org_address: None,
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    }
    .into_new_fn_config()
    .unwrap();
    add_fn(main, secure, &new).await.unwrap();
}

/// The page with register `FN_A`; the audit rows before anything is added.
async fn page() -> (WUi, usize) {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure).await;
    let before = audit_rows(&ui.main).await.len();
    (ui, before)
}

/// "Додати касира": cashier `inn` with the key container `key`, uploaded.
async fn page_adds(ui: &WUi, inn: &str, key: &[u8]) -> Resp {
    let (cookie, csrf) = sign_in(&ui.router).await;
    send(
        &ui.router,
        multipart(
            &format!("/kasa/{FN_A}/kasyr"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("name", "Касир"),
                ("inn", inn),
                ("password", PASSWORD),
            ],
            Some(("key_file", "cashier.jks", key)),
        ),
    )
    .await
}

async fn page_operators(secure: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT operator_id FROM operators ORDER BY id")
        .fetch_all(secure)
        .await
        .unwrap()
}

/// The audit rows of registering an operator written after the first `before`.
async fn page_events(main: &SqlitePool, before: usize) -> Vec<String> {
    audit_after(main, before)
        .await
        .into_iter()
        .map(|r| r.2)
        .filter(|e| e.starts_with("ADMIN_OPERATOR"))
        .collect()
}

#[tokio::test]
async fn the_page_refuses_a_key_issued_to_another_person_and_keeps_nothing() {
    let (ui, before) = page().await;

    let r = page_adds(&ui, SOMEONE_ELSE, &key_issued_to(HOLDER)).await;

    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        text.contains(
            "Сертифікат ключа видано іншій особі (податковий номер …7321), а не цьому касиру \
             (…7654) — касира не додано."
        ),
        "{text}"
    );
    assert!(
        text.contains("Додайте касира під податковим номером власника сертифіката"),
        "what to do: {text}"
    );
    assert!(
        !r.body.contains(HOLDER),
        "the holder's number only by its last four digits"
    );
    assert!(page_operators(&ui.secure).await.is_empty());
    assert!(page_events(&ui.main, before).await.is_empty());
    assert!(
        files_under(&ui.keys_dir).is_empty(),
        "the upload is removed"
    );
}

#[tokio::test]
async fn the_page_registers_the_key_under_its_holders_tax_number() {
    let (ui, before) = page().await;

    let r = page_adds(&ui, HOLDER, &key_issued_to(HOLDER)).await;

    ok_page(&r);
    assert!(
        visible_text(&r.body).contains("Касира додано"),
        "{}",
        r.body
    );
    assert_eq!(page_operators(&ui.secure).await, [HOLDER]);
    assert_eq!(page_events(&ui.main, before).await, REGISTERED);
}

#[tokio::test]
async fn the_page_registers_a_key_whose_certificate_names_no_tax_number_as_before() {
    let (ui, before) = page().await;

    let r = page_adds(&ui, SOMEONE_ELSE, &key_naming_nobody()).await;

    ok_page(&r);
    assert!(
        visible_text(&r.body).contains("Касира додано"),
        "{}",
        r.body
    );
    assert_eq!(page_operators(&ui.secure).await, [SOMEONE_ELSE]);
    assert_eq!(page_events(&ui.main, before).await, REGISTERED);
}
