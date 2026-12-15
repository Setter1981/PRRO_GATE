//! `prro admin import-webcheck-operators` (`prro::webcheck_import`): the cashiers of ONE WebCheck
//! register imported onto a gateway register with the key files and passwords WebCheck holds,
//! through add-operator's own registration. Fake WebCheck folders (`webcheck_fake`), real
//! migrated gateway databases, the service's own key loader over JKS test keys (a stand-in
//! loader only where a certificate must name a tax number).

mod admin_ui_common;
mod admin_ui_write_common;
mod common;
mod webcheck_fake;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use admin_ui_write_common::NoNetwork;
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use prro::crypto::session::SigningSession;
use prro::crypto::{
    CertDer, CryptoError, CryptoProvider, DstuVerifyResult, FetchKind, SignCmsRequest,
    SignedCmsBytes,
};
use prro::runtime::bindings::{KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::key_loader::JksOperatorKeyLoader;
use prro::services::write_path::stage_sign::SigningContext;
use prro::webcheck_import::{run_with, webcheck_password, ImportRequest, AUDIT_EVENT};
use webcheck_fake::*;

/// The gateway register.
const FN: &str = "4000000001";
/// The register's number in WebCheck (a test register: another number is allowed).
const WC: &str = "3000123456";
/// Another WebCheck register on the same PC.
const WC_OTHER: &str = "3000654321";

const IVAN: &str = "2905117321";
const IVAN_NAME: &str = "Іваненко Іван";
const IVAN_PW: &str = "Sm3reka-Vesna-2468";
const PETRO: &str = "3112407654";
const PETRO_NAME: &str = "Петренко Петро";
const PETRO_PW: &str = "Dnipro-Leleka-1357";
/// The other register's cashier.
const OLENA: &str = "2718281828";
const OLENA_NAME: &str = "Олененко Олена";
const OLENA_PW: &str = "Kalyna-Yavir-8642";

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 15, 9, 0, 0).unwrap()
}

// ── the stand ──────────────────────────────────────────────────────────────────────────────

struct Stand {
    dir: tempfile::TempDir,
}

impl Stand {
    /// A gateway with register `FN` in `fiscal_mode`.
    async fn new(fiscal_mode: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        add_register(dir.path(), FN, fiscal_mode).await;
        Self { dir }
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    fn config(&self) -> PathBuf {
        self.root().join("prro.toml")
    }
    fn webcheck(&self) -> PathBuf {
        self.root().join("WebCheck")
    }
    fn keys(&self) -> PathBuf {
        self.root().join("keys")
    }
    fn key(&self, name: &str, bytes: &[u8]) -> PathBuf {
        key_file(&self.keys(), name, bytes)
    }
    /// WebCheck register `WC` with Ivan and Petro, each with his own valid key.
    async fn two_cashiers(&self) -> (PathBuf, PathBuf) {
        let ivan = self.key("ivan.jks", &valid_key(IVAN_PW));
        let petro = self.key("petro.jks", &valid_key(PETRO_PW));
        write_register(
            &self.webcheck(),
            WC,
            &[
                Row::new(IVAN_NAME, &ivan, IVAN_PW, IVAN),
                Row::new(PETRO_NAME, &petro, PETRO_PW, PETRO),
            ],
        )
        .await;
        (ivan, petro)
    }
}

fn request(webcheck_dir: &Path, webcheck_fn: &str) -> ImportRequest {
    ImportRequest {
        fiscal_number: FN.into(),
        webcheck_dir: webcheck_dir.into(),
        webcheck_fn: webcheck_fn.into(),
        only_inn: Vec::new(),
        dry_run: false,
    }
}

struct Run {
    code: i32,
    out: String,
    err: String,
}

async fn run(s: &Stand, req: &ImportRequest) -> Run {
    run_by(s, req, &NoNetwork, &JksOperatorKeyLoader).await
}

async fn run_by(
    s: &Stand,
    req: &ImportRequest,
    provider: &dyn CryptoProvider,
    loader: &dyn OperatorKeyLoader,
) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_with(
        &s.config(),
        req,
        provider,
        loader,
        now(),
        &mut out,
        &mut err,
    )
    .await;
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn line(r: &Run, text: &str) {
    assert!(
        r.out.lines().any(|l| l == text),
        "no line {text:?} in:\n{}{}",
        r.out,
        r.err
    );
}

/// What is written in the gateway: active operators of `FN` and the audit rows.
async fn written(s: &Stand) -> (Vec<(String, String, String, bool)>, Vec<AuditRow>) {
    let (main, secure) = gateway(s.root()).await;
    let ops = operators(&secure, FN).await;
    let rows = audit(&main).await;
    secure.close().await;
    main.close().await;
    (ops, rows)
}

fn summary(rows: &[AuditRow]) -> serde_json::Value {
    let row = rows
        .iter()
        .find(|r| r.0 == AUDIT_EVENT)
        .expect("the summary audit row");
    assert_eq!(row.1, FN);
    serde_json::from_str(row.3.as_deref().unwrap()).unwrap()
}

fn count(rows: &[AuditRow], event: &str) -> usize {
    rows.iter().filter(|r| r.0 == event).count()
}

// ── the log capture ────────────────────────────────────────────────────────────────────────

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Logs {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

/// Every `tracing` event of the process, at every level.
fn capture() -> Logs {
    static LOGS: OnceLock<Logs> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Logs::default();
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .finish(),
        )
        .unwrap();
        logs
    })
    .clone()
}

// ── the happy path ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn two_cashiers_are_imported_with_the_keys_and_passwords_webcheck_holds() {
    let s = Stand::new("test").await;
    let (ivan, petro) = s.two_cashiers().await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!("WebCheck register {WC} -> gateway register {FN}"),
    );
    line(
        &r,
        &format!(
            "  imported      {IVAN_NAME} (…7321): key file exists, opens, valid until 2049-12-31"
        ),
    );
    line(
        &r,
        &format!(
            "  imported      {PETRO_NAME} (…7654): key file exists, opens, valid until 2049-12-31"
        ),
    );
    line(
        &r,
        "imported 2, already on the gateway 0, skipped 0, left out 0",
    );

    let (ops, rows) = written(&s).await;
    // The first one imported is the register's primary, as with add-operator.
    assert_eq!(
        ops,
        vec![
            (
                IVAN.to_string(),
                IVAN_NAME.to_string(),
                ivan.display().to_string(),
                true
            ),
            (
                PETRO.to_string(),
                PETRO_NAME.to_string(),
                petro.display().to_string(),
                false
            ),
        ]
    );
    // The stored password is WebCheck's, under the gateway's own encoding.
    let (_main, secure) = gateway(s.root()).await;
    let enc: Vec<u8> =
        sqlx::query_scalar("SELECT key_pass_enc FROM operators WHERE operator_id = ?")
            .bind(IVAN)
            .fetch_one(&secure)
            .await
            .unwrap();
    assert_ne!(enc, IVAN_PW.as_bytes());
    assert_eq!(&Coding::decode(&enc).unwrap()[..], IVAN_PW.as_bytes());
    // add-operator's own audit rows, for each; then the summary.
    assert_eq!(count(&rows, "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED"), 2);
    assert_eq!(count(&rows, "ADMIN_OPERATOR_REGISTERED"), 2);
    let p = summary(&rows);
    assert_eq!(p["webcheck_fn"], WC);
    assert_eq!(p["imported"], 2);
    assert_eq!(p["already_registered"], 0);
    assert_eq!(p["skipped"], 0);
    assert_eq!(p["left_out"], 0);
    assert_eq!(p["cashiers"][0]["inn_last4"], "7321");
    assert_eq!(p["cashiers"][0]["outcome"], "imported");
    assert_eq!(p["cashiers"][1]["inn_last4"], "7654");
}

#[tokio::test]
async fn a_re_run_leaves_the_imported_cashiers_as_they_are() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    assert_eq!(run(&s, &request(&s.webcheck(), WC)).await.code, 0);
    let (ops_before, rows_before) = written(&s).await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!("  already       {IVAN_NAME} (…7321): on the gateway with this key — left as is"),
    );
    line(
        &r,
        &format!("  already       {PETRO_NAME} (…7654): on the gateway with this key — left as is"),
    );
    line(
        &r,
        "imported 0, already on the gateway 2, skipped 0, left out 0",
    );
    let (ops, rows) = written(&s).await;
    assert_eq!(ops, ops_before);
    assert_eq!(
        count(&rows, "ADMIN_OPERATOR_REGISTERED"),
        count(&rows_before, "ADMIN_OPERATOR_REGISTERED")
    );
    assert_eq!(
        count(&rows, "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED"),
        count(&rows_before, "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED")
    );
    assert_eq!(count(&rows, AUDIT_EVENT), 2);
    let last = rows.iter().rev().find(|r| r.0 == AUDIT_EVENT).unwrap();
    let p: serde_json::Value = serde_json::from_str(last.3.as_deref().unwrap()).unwrap();
    assert_eq!(p["already_registered"], 2);
    assert_eq!(p["cashiers"][0]["outcome"], "already_registered");
}

#[tokio::test]
async fn a_cashier_on_the_gateway_with_another_key_is_left_as_is() {
    let s = Stand::new("test").await;
    let (_ivan, _petro) = s.two_cashiers().await;
    // Ivan is on the gateway already, with another key (another certificate).
    let old = s.key("ivan-old.jks", &expired_key("old-secret-1"));
    let (main, secure) = gateway(s.root()).await;
    prro::admin::add_operator(
        &main,
        &secure,
        prro::admin::AddOperatorInput {
            operator_id: IVAN.into(),
            name: IVAN_NAME.into(),
            key_path: old.display().to_string(),
            fiscal_number: FN.into(),
            password: zeroize::Zeroizing::new(b"old-secret-1".to_vec()),
        },
    )
    .await
    .unwrap();
    secure.close().await;
    main.close().await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!(
            "  skipped       {IVAN_NAME} (…7321): on the gateway already, with another key — left \
             as is (renew-operator-key gives him a new one)"
        ),
    );
    line(
        &r,
        "imported 1, already on the gateway 0, skipped 1, left out 0",
    );
    let (ops, _) = written(&s).await;
    assert_eq!(ops[0].0, IVAN);
    assert_eq!(
        ops[0].2,
        old.display().to_string(),
        "his key is not changed"
    );
    assert_eq!(ops[1].0, PETRO);
}

// ── skipped cashiers ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_missing_key_file_is_skipped_by_name_and_the_import_goes_on() {
    let s = Stand::new("test").await;
    let petro = s.key("petro.jks", &valid_key(PETRO_PW));
    let absent = s.keys().join("ivan-is-not-here.jks");
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &absent, IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &petro, PETRO_PW, PETRO),
        ],
    )
    .await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!("  skipped       {IVAN_NAME} (…7321): key file missing"),
    );
    line(
        &r,
        "imported 1, already on the gateway 0, skipped 1, left out 0",
    );
    assert!(
        !r.out.contains("ivan-is-not-here"),
        "no key path is printed"
    );
    let (ops, rows) = written(&s).await;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].0, PETRO);
    let p = summary(&rows);
    assert_eq!(p["skipped"], 1);
    assert_eq!(p["cashiers"][0]["outcome"], "skipped");
    assert_eq!(p["cashiers"][0]["reason"], "key file missing");
    assert_eq!(p["cashiers"][1]["reason"], serde_json::Value::Null);
}

#[tokio::test]
async fn a_key_that_does_not_open_with_webchecks_password_is_skipped() {
    let s = Stand::new("test").await;
    let ivan = s.key("ivan.jks", &valid_key(IVAN_PW));
    let petro = s.key("petro.jks", &valid_key(PETRO_PW));
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &ivan, "Not-His-Password-11", IVAN),
            Row::new(PETRO_NAME, &petro, PETRO_PW, PETRO),
        ],
    )
    .await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!(
            "  skipped       {IVAN_NAME} (…7321): key file exists, but the key does not open \
             with the password WebCheck holds"
        ),
    );
    let (ops, _) = written(&s).await;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].0, PETRO);
}

#[tokio::test]
async fn an_expired_key_is_skipped_with_its_end_date() {
    let s = Stand::new("test").await;
    let ivan = s.key("ivan.jks", &expired_key(IVAN_PW));
    let petro = s.key("petro.jks", &valid_key(PETRO_PW));
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &ivan, IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &petro, PETRO_PW, PETRO),
        ],
    )
    .await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!(
            "  skipped       {IVAN_NAME} (…7321): key file exists and opens, but its certificate \
             expired on 2023-11-14"
        ),
    );
    let (ops, _) = written(&s).await;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].0, PETRO);
}

#[tokio::test]
async fn rows_without_a_tax_number_a_name_or_a_password_are_skipped() {
    let s = Stand::new("test").await;
    let ivan = s.key("ivan.jks", &valid_key(IVAN_PW));
    let petro = s.key("petro.jks", &valid_key(PETRO_PW));
    let olena = s.key("olena.jks", &valid_key(OLENA_PW));
    let mut no_password = Row::new(OLENA_NAME, &olena, OLENA_PW, OLENA);
    no_password.keypass = String::new();
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &ivan, IVAN_PW, ""),
            Row::new("", &petro, PETRO_PW, PETRO),
            no_password,
        ],
    )
    .await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    line(
        &r,
        &format!("  skipped       {IVAN_NAME} (…): WebCheck holds no tax number for this cashier"),
    );
    line(
        &r,
        "  skipped        (…7654): WebCheck holds no name for this cashier",
    );
    line(
        &r,
        &format!(
            "  skipped       {OLENA_NAME} (…1828): WebCheck holds no readable key password for \
             this cashier"
        ),
    );
    assert!(written(&s).await.0.is_empty());
}

#[tokio::test]
async fn nobody_imported_is_a_failure_with_exit_code_65_and_still_recorded() {
    let s = Stand::new("test").await;
    let ivan = s.key("ivan.jks", &expired_key(IVAN_PW));
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &ivan, IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &s.keys().join("absent.jks"), PETRO_PW, PETRO),
        ],
    )
    .await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    assert!(r.err.contains("nobody could be imported"), "{}", r.err);
    line(
        &r,
        "imported 0, already on the gateway 0, skipped 2, left out 0",
    );
    let (ops, rows) = written(&s).await;
    assert!(ops.is_empty());
    assert_eq!(summary(&rows)["skipped"], 2);
}

// ── WebCheck's deferred keys ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_deferred_key_row_is_never_imported_neither_as_a_cashier_nor_as_his_key() {
    let s = Stand::new("test").await;
    let ivan = s.key("ivan.jks", &valid_key(IVAN_PW));
    let renewed = s.key("ivan-renewed.jks", &valid_key("Renewed-Key-Pass-77"));
    let orphan = s.key("orphan.jks", &valid_key("Orphan-Key-Pass-55"));
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &ivan, IVAN_PW, IVAN),
            Row::new(
                "Відкладений ключ",
                &renewed,
                "Renewed-Key-Pass-77",
                &format!("R{IVAN}"),
            ),
            Row::new(
                "Відкладений ключ",
                &orphan,
                "Orphan-Key-Pass-55",
                &format!("R{PETRO}"),
            ),
        ],
    )
    .await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!(
            "  imported      {IVAN_NAME} (…7321): key file exists, opens, valid until 2049-12-31"
        ),
    );
    for l4 in ["7321", "7654"] {
        line(
            &r,
            &format!(
                "  deferred key  (…{l4}): WebCheck holds a deferred (renewed) key of this \
                 cashier — not imported: WebCheck itself switches to it when his current key is \
                 about to end; when it has, give it to the gateway with renew-operator-key"
            ),
        );
    }
    assert!(!r.out.contains("Відкладений"), "{}", r.out);
    line(
        &r,
        "imported 1, already on the gateway 0, skipped 0, left out 0",
    );
    let (ops, rows) = written(&s).await;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].0, IVAN);
    assert_eq!(ops[0].2, ivan.display().to_string(), "his CURRENT key");
    let p = summary(&rows);
    assert_eq!(
        p["deferred_keys_not_imported"],
        serde_json::json!(["7321", "7654"])
    );
}

// ── --only-inn ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn only_inn_picks_one_cashier_of_two() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    let mut req = request(&s.webcheck(), WC);
    req.only_inn = vec![PETRO.into(), "1999000111".into()];

    let r = run(&s, &req).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!("  left out      {IVAN_NAME} (…7321): not named by --only-inn"),
    );
    line(
        &r,
        &format!(
            "  imported      {PETRO_NAME} (…7654): key file exists, opens, valid until 2049-12-31"
        ),
    );
    line(
        &r,
        "  not found     (…0111): --only-inn names no cashier of this WebCheck register",
    );
    assert!(!r.out.contains("(…7654): --only-inn names"), "{}", r.out);
    line(
        &r,
        "imported 1, already on the gateway 0, skipped 0, left out 1",
    );
    let (ops, rows) = written(&s).await;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].0, PETRO);
    let p = summary(&rows);
    assert_eq!(p["left_out"], 1);
    assert_eq!(p["only_inn_not_found"], serde_json::json!(["0111"]));
}

#[tokio::test]
async fn only_inn_leaves_out_the_deferred_keys_of_cashiers_it_does_not_name() {
    let s = Stand::new("test").await;
    let ivan = s.key("ivan.jks", &valid_key(IVAN_PW));
    let petro = s.key("petro.jks", &valid_key(PETRO_PW));
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &ivan, IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &petro, PETRO_PW, PETRO),
            Row::new("Відкладений ключ", &ivan, IVAN_PW, &format!("R{IVAN}")),
        ],
    )
    .await;
    let mut req = request(&s.webcheck(), WC);
    req.only_inn = vec![PETRO.into()];

    let r = run(&s, &req).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(!r.out.contains("deferred key"), "{}", r.out);
}

// ── the dry run ────────────────────────────────────────────────────────────────────────────

/// Row counts of the gateway's tables a registration writes.
async fn footprint(s: &Stand) -> Vec<i64> {
    let (main, secure) = gateway(s.root()).await;
    let mut counts = Vec::new();
    for (pool, table) in [
        (&secure, "operators"),
        (&secure, "tax_groups"),
        (&secure, "payment_methods"),
        (&main, "audit_log"),
    ] {
        let n: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool)
            .await
            .unwrap();
        counts.push(n);
    }
    secure.close().await;
    main.close().await;
    counts
}

#[tokio::test]
async fn a_dry_run_checks_everything_and_writes_nothing() {
    let s = Stand::new("test").await;
    let ivan = s.key("ivan.jks", &valid_key(IVAN_PW));
    let petro = s.key("petro.jks", &expired_key(PETRO_PW));
    // A key-only container: the real run fetches its certificate from the CA; a dry run must
    // not (NoNetwork fails the test if asked) and must not save anything beside it.
    let olena = s.key("olena.pfx", KEY_ONLY_PFX);
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &ivan, IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &petro, PETRO_PW, PETRO),
            Row::new(OLENA_NAME, &olena, KEY_ONLY_PFX_PASSWORD, OLENA),
        ],
    )
    .await;
    let before = footprint(&s).await;
    let key_files = file_names(&s.keys());
    let mut req = request(&s.webcheck(), WC);
    req.dry_run = true;

    let r = run(&s, &req).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!("WebCheck register {WC} -> gateway register {FN} (dry run: nothing is written)"),
    );
    line(
        &r,
        &format!(
            "  would import  {IVAN_NAME} (…7321): key file exists, opens, valid until 2049-12-31"
        ),
    );
    line(
        &r,
        &format!(
            "  skipped       {PETRO_NAME} (…7654): key file exists and opens, but its \
             certificate expired on 2023-11-14"
        ),
    );
    line(
        &r,
        &format!(
            "  would import  {OLENA_NAME} (…1828): key file exists and opens; it carries no \
             certificate — the import fetches it from the CA and checks it then"
        ),
    );
    line(
        &r,
        "would import 2, already on the gateway 0, skipped 1, left out 0",
    );
    assert_eq!(footprint(&s).await, before, "nothing is written");
    assert_eq!(
        file_names(&s.keys()),
        key_files,
        "nothing is saved beside a key"
    );

    // And then the real run does it.
    req.dry_run = false;
    let r = run_by(
        &s,
        &req,
        &Ca(Some(VALID_CERT.to_vec())),
        &JksOperatorKeyLoader,
    )
    .await;
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        "imported 2, already on the gateway 0, skipped 1, left out 0",
    );
}

#[tokio::test]
async fn a_dry_run_names_who_is_already_on_the_gateway() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    assert_eq!(run(&s, &request(&s.webcheck(), WC)).await.code, 0);
    let before = footprint(&s).await;
    let mut req = request(&s.webcheck(), WC);
    req.dry_run = true;

    let r = run(&s, &req).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        "would import 0, already on the gateway 2, skipped 0, left out 0",
    );
    assert_eq!(footprint(&s).await, before);
}

// ── a key without its certificate ──────────────────────────────────────────────────────────

/// A CA that answers with `cert`, or fails.
struct Ca(Option<Vec<u8>>);

#[async_trait]
impl CryptoProvider for Ca {
    async fn sign_cms_detached(
        &self,
        _: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        panic!("the import must not sign")
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        panic!("the import must not verify")
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        panic!("the import must not decrypt")
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: Duration,
    ) -> Result<CertDer, CryptoError> {
        self.0.clone().map(CertDer).ok_or(CryptoError::CertFetch {
            reason: FetchKind::AllUrlsFailed,
        })
    }
}

#[tokio::test]
async fn a_key_without_its_certificate_gets_it_from_the_ca_as_add_operator_does() {
    let s = Stand::new("test").await;
    let olena = s.key("olena.pfx", KEY_ONLY_PFX);
    write_register(
        &s.webcheck(),
        WC,
        &[Row::new(OLENA_NAME, &olena, KEY_ONLY_PFX_PASSWORD, OLENA)],
    )
    .await;

    let r = run_by(
        &s,
        &request(&s.webcheck(), WC),
        &Ca(Some(VALID_CERT.to_vec())),
        &JksOperatorKeyLoader,
    )
    .await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!(
            "  imported      {OLENA_NAME} (…1828): key file exists, opens, valid until 2049-12-31"
        ),
    );
    assert_eq!(file_names(&s.keys()), vec!["olena.cer", "olena.pfx"]);
    assert_eq!(written(&s).await.0.len(), 1);
}

#[tokio::test]
async fn a_key_whose_certificate_the_ca_does_not_give_is_skipped() {
    let s = Stand::new("test").await;
    let olena = s.key("olena.pfx", KEY_ONLY_PFX);
    write_register(
        &s.webcheck(),
        WC,
        &[Row::new(OLENA_NAME, &olena, KEY_ONLY_PFX_PASSWORD, OLENA)],
    )
    .await;

    let r = run_by(
        &s,
        &request(&s.webcheck(), WC),
        &Ca(None),
        &JksOperatorKeyLoader,
    )
    .await;

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    line(
        &r,
        &format!(
            "  skipped       {OLENA_NAME} (…1828): key file exists and opens, but it carries no \
             certificate and the certificate could not be fetched from the CA"
        ),
    );
    assert_eq!(file_names(&s.keys()), vec!["olena.pfx"]);
    assert!(written(&s).await.0.is_empty());
}

// ── whose key ──────────────────────────────────────────────────────────────────────────────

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

fn dn(attrs: &[(&[u8], &str)]) -> Vec<u8> {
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

/// A certificate structure whose subject names the tax number `tin` (`serialNumber=TINUA-…`)
/// — what the gateway reads of a certificate; nothing in it is signed.
fn cert_of(tin: &str) -> Vec<u8> {
    let serial = format!("TINUA-{tin}");
    let subject: Vec<(&[u8], &str)> = vec![
        (&[0x55, 0x04, 0x03], "Касир"),
        (&[0x55, 0x04, 0x05], serial.as_str()),
    ];
    let tbs = [
        tlv(0x02, &[1]),
        tlv(0x30, &[]),
        dn(&[(&[0x55, 0x04, 0x03], "Test CA")]),
        tlv(
            0x30,
            &[tlv(0x17, b"250101000000Z"), tlv(0x17, b"301231000000Z")].concat(),
        ),
        dn(&subject),
    ]
    .concat();
    tlv(0x30, &tlv(0x30, &tbs))
}

/// Key files by path: the certificate and the password that opens it.
type StandInKeys = HashMap<String, (Vec<u8>, Vec<u8>)>;

#[derive(Default)]
struct StandIn(Mutex<StandInKeys>);

impl StandIn {
    fn put(&self, path: &Path, cert: Vec<u8>, password: &str) {
        std::fs::write(path, b"stand-in key file").unwrap();
        self.0.lock().unwrap().insert(
            path.display().to_string(),
            (cert, password.as_bytes().to_vec()),
        );
    }
}

#[async_trait]
impl OperatorKeyLoader for StandIn {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let path = key_path.display().to_string();
        let Some((cert, pw)) = self.0.lock().unwrap().get(&path).cloned() else {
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
            Utc.with_ymd_and_hms(2030, 12, 31, 0, 0, 0).unwrap(),
        );
        Ok(ctx)
    }
}

#[tokio::test]
async fn a_key_whose_certificate_names_another_person_is_skipped() {
    let s = Stand::new("test").await;
    std::fs::create_dir_all(s.keys()).unwrap();
    let keys = StandIn::default();
    let ivan = s.keys().join("ivan.key");
    let petro = s.keys().join("petro.key");
    // Ivan's row points at a key issued to somebody else; Petro's at his own.
    keys.put(&ivan, cert_of("1888777666"), IVAN_PW);
    keys.put(&petro, cert_of(PETRO), PETRO_PW);
    write_register(
        &s.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &ivan, IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &petro, PETRO_PW, PETRO),
        ],
    )
    .await;

    let r = run_by(&s, &request(&s.webcheck(), WC), &NoNetwork, &keys).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        &format!(
            "  skipped       {IVAN_NAME} (…7321): the key's certificate is issued to another \
             person (tax number …7666), not to this cashier"
        ),
    );
    line(
        &r,
        &format!(
            "  imported      {PETRO_NAME} (…7654): key file exists, opens, valid until 2030-12-31"
        ),
    );
    assert!(!r.out.contains("1888777666"));
    let (ops, _) = written(&s).await;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].0, PETRO);
}

// ── where it runs ──────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn beside_a_running_gateway_the_import_runs_and_says_so() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    let db = s.root().join("main.db");
    let _main_lock = prro::runtime::singleton::acquire(&db).expect("the service's main lock");
    let _serving = prro::runtime::singleton::acquire_serving(&db).expect("the service's mark");

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.err.contains("the gateway is running"), "{}", r.err);
    line(
        &r,
        "imported 2, already on the gateway 0, skipped 0, left out 0",
    );
}

#[tokio::test]
async fn with_the_gateway_stopped_the_import_says_nothing_about_a_running_one() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(!r.err.contains("the gateway is running"), "{}", r.err);
}

// ── the secrets ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_import_shows_no_password_and_no_full_tax_number_anywhere() {
    let logs = capture();
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    logs.clear();

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let logged = logs.text();
    assert!(
        logged.contains("sqlx::query") && logged.contains("FROM OPERATORS"),
        "the capture must see the run's log: {logged}"
    );
    let (_, rows) = written(&s).await;
    assert_eq!(count(&rows, "ADMIN_OPERATOR_REGISTERED"), 2);
    assert_no_secrets(
        &[("stdout", &r.out), ("stderr", &r.err), ("log", &logged)],
        &rows,
        &[IVAN_PW, PETRO_PW],
        &[IVAN, PETRO],
    );
}

#[tokio::test]
async fn a_key_that_does_not_open_shows_no_password_and_no_full_tax_number_anywhere() {
    let logs = capture();
    let s = Stand::new("test").await;
    let ivan = s.key("ivan.jks", &valid_key(IVAN_PW));
    write_register(
        &s.webcheck(),
        WC,
        &[Row::new(IVAN_NAME, &ivan, "Wr0ng-Guess-Pass-31", IVAN)],
    )
    .await;
    logs.clear();

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    assert!(r.out.contains("does not open"), "{}", r.out);
    let logged = logs.text();
    assert!(logged.contains("FROM OPERATORS"), "{logged}");
    let (_, rows) = written(&s).await;
    assert_no_secrets(
        &[("stdout", &r.out), ("stderr", &r.err), ("log", &logged)],
        &rows,
        &["Wr0ng-Guess-Pass-31", IVAN_PW],
        &[IVAN],
    );
}

// ── WebCheck's files ───────────────────────────────────────────────────────────────────────

fn mtime(p: &Path) -> SystemTime {
    std::fs::metadata(p).unwrap().modified().unwrap()
}

fn atime(p: &Path) -> SystemTime {
    std::fs::metadata(p).unwrap().accessed().unwrap()
}

/// Set a file's access time far into the past (2001), its content and mtime untouched.
fn age(p: &Path) -> SystemTime {
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::open(p)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_accessed(t))
        .unwrap();
    assert_eq!(atime(p), t);
    t
}

#[tokio::test]
async fn the_webcheck_database_is_left_byte_for_byte_as_it_was_with_nothing_beside_it() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    let db = database(&s, WC);
    let bytes = std::fs::read(&db).unwrap();
    let modified = mtime(&db);
    let folder = file_names(&s.webcheck().join("DB"));
    assert_eq!(folder, vec![format!("{WC}.db")]);

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_eq!(std::fs::read(&db).unwrap(), bytes);
    assert_eq!(mtime(&db), modified);
    // No -journal, -wal or -shm appeared beside it.
    assert_eq!(file_names(&s.webcheck().join("DB")), folder);
    assert_eq!(file_names(&s.webcheck()), vec!["DB"]);
}

/// WebCheck may be running, even in the middle of a write: the import reads past its lock
/// (immutable — no locking at all) and does not wait for it.
#[tokio::test]
async fn webcheck_holding_its_database_locked_does_not_stop_the_import() {
    use sqlx::{ConnectOptions, Connection};
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    // WebCheck, as it were, writing: an EXCLUSIVE lock on its database.
    let mut webcheck = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(database(&s, WC))
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut webcheck)
        .await
        .unwrap();
    let started = std::time::Instant::now();

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    let took = started.elapsed();
    sqlx::query("ROLLBACK")
        .execute(&mut webcheck)
        .await
        .unwrap();
    webcheck.close().await.unwrap();
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        "imported 2, already on the gateway 0, skipped 0, left out 0",
    );
    assert!(
        took < Duration::from_secs(4),
        "the import waited for WebCheck's lock: {took:?}"
    );
}

fn database(s: &Stand, register: &str) -> PathBuf {
    prro::webcheck_import::database_path(&s.webcheck(), register)
}

/// Proof by the file's access time: the filesystem records a read (the control: the database
/// imported from is read, its access time moves), and the other register's database is not read
/// (its access time stays).
#[tokio::test]
async fn importing_one_register_leaves_the_other_registers_database_unopened() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    let olena = s.key("olena.jks", &valid_key(OLENA_PW));
    write_register(
        &s.webcheck(),
        WC_OTHER,
        &[Row::new(OLENA_NAME, &olena, OLENA_PW, OLENA)],
    )
    .await;
    let other = database(&s, WC_OTHER);
    let other_bytes = std::fs::read(&other).unwrap();
    let other_modified = mtime(&other);
    let aged = age(&other);
    let control = age(&database(&s, WC));

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(
        atime(&database(&s, WC)) > control,
        "control: reading a database moves its access time on this filesystem"
    );
    assert_eq!(
        atime(&other),
        aged,
        "the other register's database was opened"
    );
    assert_eq!(mtime(&other), other_modified);
    assert_eq!(std::fs::read(&other).unwrap(), other_bytes);
    let (ops, _) = written(&s).await;
    assert!(ops.iter().all(|o| o.0 != OLENA), "{ops:?}");
    assert_eq!(ops.len(), 2);
}

// ── refusals: nothing read, nothing written ────────────────────────────────────────────────

async fn assert_nothing_written(s: &Stand) {
    let (ops, rows) = written(s).await;
    assert!(ops.is_empty(), "{ops:?}");
    assert_eq!(count(&rows, AUDIT_EVENT), 0);
    assert_eq!(count(&rows, "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED"), 0);
}

#[tokio::test]
async fn a_register_number_that_is_not_digits_is_refused() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    for bad in [format!("{WC}_TS"), format!("../DB/{WC}"), String::new()] {
        let r = run(&s, &request(&s.webcheck(), &bad)).await;
        assert_eq!(r.code, 64, "{bad:?}: {}{}", r.out, r.err);
        assert!(
            r.err
                .contains("--webcheck-fn must be the register's number in WebCheck, digits only"),
            "{}",
            r.err
        );
        assert!(r.out.is_empty());
    }
    assert_nothing_written(&s).await;
}

#[tokio::test]
async fn a_register_not_on_the_gateway_is_refused() {
    let s = Stand::new("test").await;
    s.two_cashiers().await;
    let mut req = request(&s.webcheck(), WC);
    req.fiscal_number = "4000000009".into();

    let r = run(&s, &req).await;

    assert_eq!(r.code, 64, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(
            "register 4000000009 is not on this gateway — add it with `prro admin add-fn` first"
        ),
        "{}",
        r.err
    );
    assert_nothing_written(&s).await;
}

#[tokio::test]
async fn a_production_register_takes_the_cashiers_of_the_same_register_only() {
    let s = Stand::new("prod").await;
    s.two_cashiers().await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 64, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(&format!(
            "register {FN} is a production register: its cashiers are imported only from the \
             same register in WebCheck (--webcheck-fn {FN}), not from register {WC}"
        )),
        "{}",
        r.err
    );
    assert_nothing_written(&s).await;
}

#[tokio::test]
async fn a_production_register_imports_from_its_own_register_in_webcheck() {
    let s = Stand::new("prod").await;
    let ivan = s.key("ivan.jks", &valid_key(IVAN_PW));
    write_register(
        &s.webcheck(),
        FN,
        &[Row::new(IVAN_NAME, &ivan, IVAN_PW, IVAN)],
    )
    .await;

    let r = run(&s, &request(&s.webcheck(), FN)).await;

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    line(
        &r,
        "imported 1, already on the gateway 0, skipped 0, left out 0",
    );
}

#[tokio::test]
async fn a_missing_database_is_refused_by_its_register_without_listing_the_folder() {
    let s = Stand::new("test").await;
    // Another register's database is there; the one asked for is not.
    let olena = s.key("olena.jks", &valid_key(OLENA_PW));
    write_register(
        &s.webcheck(),
        WC_OTHER,
        &[Row::new(OLENA_NAME, &olena, OLENA_PW, OLENA)],
    )
    .await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 66, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(&format!(
            "WebCheck has no database of register {WC} in {} (no {WC}.db there",
            s.webcheck().join("DB").display()
        )),
        "{}",
        r.err
    );
    assert!(
        !r.err.contains(WC_OTHER),
        "no other register is named: {}",
        r.err
    );
    assert!(r.out.is_empty());
    assert_nothing_written(&s).await;
}

#[tokio::test]
async fn a_database_without_webchecks_operators_table_is_refused() {
    let s = Stand::new("test").await;
    write_foreign_database(&s.webcheck(), WC).await;

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(&format!(
            "the WebCheck database of register {WC} has no OPERATORS table"
        )),
        "{}",
        r.err
    );
    assert_nothing_written(&s).await;
}

#[tokio::test]
async fn a_file_that_is_no_database_is_refused_as_unreadable() {
    let s = Stand::new("test").await;
    std::fs::create_dir_all(s.webcheck().join("DB")).unwrap();
    std::fs::write(database(&s, WC), vec![0x5Au8; 4096]).unwrap();

    let r = run(&s, &request(&s.webcheck(), WC)).await;

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(&format!(
            "the WebCheck database of register {WC} could not be read ("
        )),
        "{}",
        r.err
    );
    assert_nothing_written(&s).await;
}

// ── WebCheck's password form ───────────────────────────────────────────────────────────────

fn password(stored: &str) -> Option<String> {
    webcheck_password(stored).map(|p| String::from_utf8(p.to_vec()).unwrap())
}

#[test]
fn webchecks_password_form_is_undone() {
    // Worked by hand from the format: "ab" = bytes 097 098 → digits moved up by
    // length + position + 3 → 998222, salt 1234 appended, reversed.
    assert_eq!(password("4321222899").as_deref(), Some("ab"));
    // The shortest form: one byte.
    assert_eq!(password("0000566").as_deref(), Some("a"));
    // The test's own writer of the form, any salt, any ASCII.
    for p in [IVAN_PW, "1", "Пароль"] {
        let bytes: Vec<u8> = if p.is_ascii() {
            p.as_bytes().to_vec()
        } else {
            // Windows-1251: П а р о л ь
            vec![0xCF, 0xE0, 0xF0, 0xEE, 0xEB, 0xFC]
        };
        for salt in ["0000", "9999", "4817"] {
            assert_eq!(password(&obfuscate(&bytes, salt)).as_deref(), Some(p));
        }
    }
    // WebCheck trims the password when it uses it.
    assert_eq!(
        password(&obfuscate(b"  ab ", "1111")).as_deref(),
        Some("ab")
    );
    assert_eq!(
        password(&format!(" {} ", stored("ab"))).as_deref(),
        Some("ab")
    );
}

#[test]
fn a_value_not_in_webchecks_form_is_the_password_as_written() {
    for plain in ["Kv1t-Pass", "12345678", "1234", "123456", "0000999"] {
        // "0000999" has the form's shape but no byte behind it (321 > 255).
        assert_eq!(password(plain).as_deref(), Some(plain), "{plain}");
    }
}

#[test]
fn no_password_is_none() {
    assert_eq!(password(""), None);
    assert_eq!(password("   "), None);
    // A password of spaces only.
    assert_eq!(password(&obfuscate(b"   ", "2222")), None);
    // A byte Windows-1251 leaves undefined (0x98).
    assert_eq!(password(&obfuscate(&[b'a', 0x98], "3333")), None);
}

#[test]
fn a_tax_number_shows_its_last_four_digits() {
    assert_eq!(prro::webcheck_import::last4(IVAN), "7321");
    assert_eq!(prro::webcheck_import::last4("АБ123456"), "3456");
    assert_eq!(prro::webcheck_import::last4("12"), "12");
}
