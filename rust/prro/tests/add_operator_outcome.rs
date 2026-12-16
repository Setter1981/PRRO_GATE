//! `prro admin add-operator` for a calling program — the generic entrance a migration tool for
//! another cash-register program uses (the gateway core reads no other program's data):
//! `--dry-run`, `--if-absent`, `--test-register-only` and `--outcome-codes` (the first stdout
//! line `ADD_OPERATOR_OUTCOME <TOKEN> [field=value …]`, one exit code per outcome).
//!
//! The REAL binary (`CARGO_BIN_EXE_prro`), the password on its stdin, real JKS key containers
//! opened by the service's own loader, real migrated databases. The CA is never asked: where a
//! key carries no certificate, the CA addresses are switched off first, so a CA request would
//! show as `NO_CERTIFICATE`. Every name and tax number is invented.

mod admin_ui_common;
mod admin_ui_write_common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use admin_ui_write_common::{cashier_jks, certificate_for, jks, param_d};
use async_trait::async_trait;
use prro::crypto::session::SigningSession;
use prro::crypto::{
    CertDer, CryptoError, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};

const FN: &str = "4000000001";
const PASSWORD: &str = "Kv1t-Pass-90417";
const NAME: &str = "Касир Тестовий";
/// The cashier.
const CASHIER: &str = "2905117321";
/// Somebody else.
const SOMEONE_ELSE: &str = "3112407654";
/// A key-only container (no certificate inside); its password.
const KEY_ONLY_PFX: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.pfx");
const KEY_ONLY_PFX_PASSWORD: &str = "password";
/// The key-only container's own certificate (valid until 2049-12-31; names no tax number).
const KEY_ONLY_CERT: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.cer");

// ── keys ───────────────────────────────────────────────────────────────────────────────────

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

/// The elements of the constructed DER element `der`, each whole.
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

/// The harness's signing certificate made valid until the end of 2049 and, given `tin`, issued
/// to that tax number (`serialNumber=TINUA-<tin>`); `None` names nobody. The loader reads a
/// certificate, it does not verify it.
fn certificate(tin: Option<&str>) -> Vec<u8> {
    let cert = certificate_for(&param_d());
    let parts = elements(&cert);
    let mut tbs = elements(&parts[0]);
    tbs[4] = tlv(
        0x30,
        &[tlv(0x17, b"170714024000Z"), tlv(0x17, b"491231235959Z")].concat(),
    );
    if let Some(tin) = tin {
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
                rdn(&[0x55, 0x04, 0x05], &format!("TINUA-{tin}")),
            ]
            .concat(),
        );
    }
    tlv(
        0x30,
        &[tlv(0x30, &tbs.concat()), parts[1].clone(), parts[2].clone()].concat(),
    )
}

/// A valid key issued to `tin` (`None`: naming nobody), opened by [`PASSWORD`].
fn key(tin: Option<&str>) -> Vec<u8> {
    jks(&param_d(), PASSWORD, &[certificate(tin)])
}

#[test]
fn the_test_certificates_name_whom_they_should() {
    assert_eq!(
        prro::cashier_keys::cert_person_tax_number(&certificate(Some(CASHIER))).as_deref(),
        Some(CASHIER)
    );
    assert_eq!(
        prro::cashier_keys::cert_person_tax_number(&certificate(None)),
        None
    );
    assert_ne!(certificate(Some(CASHIER)), certificate(None));
}

// ── the stand ──────────────────────────────────────────────────────────────────────────────

struct Stand {
    dir: tempfile::TempDir,
}

impl Stand {
    /// A gateway with register `FN` in `fiscal_mode` (`test` / `prod`).
    async fn new(fiscal_mode: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = |name: &str| {
            dir.path()
                .join(name)
                .display()
                .to_string()
                .replace('\\', "/")
        };
        std::fs::write(
            dir.path().join("prro.toml"),
            format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
                 secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\n\
                 listen = \"127.0.0.1:8081\"\n",
                p("main.db"),
                p("secure.db")
            ),
        )
        .unwrap();
        let (main, secure) = Self::pools(dir.path()).await;
        let new = prro::admin_w4_z0::AddFnArgs {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            fiscal_mode: fiscal_mode.into(),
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
        prro::admin_w4_z0::add_fn(&main, &secure, &new)
            .await
            .unwrap();
        secure.close().await;
        main.close().await;
        Self { dir }
    }

    async fn pools(dir: &Path) -> (sqlx::SqlitePool, sqlx::SqlitePool) {
        (
            prro::db::open_pool(&dir.join("main.db")).await.unwrap(),
            prro::db::open_secure_pool(&dir.join("secure.db"))
                .await
                .unwrap(),
        )
    }

    fn config(&self) -> String {
        self.dir.path().join("prro.toml").display().to_string()
    }

    fn key_file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let keys = self.dir.path().join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        let path = keys.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn key_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("keys"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// `add-operator` of `inn` with the key file `key_path`, `password` on stdin, `flags` added.
    fn add(&self, inn: &str, key_path: &Path, password: &str, flags: &[&str]) -> Output {
        self.add_to(FN, inn, key_path, password, flags)
    }

    /// [`Stand::add`] on the register `fiscal_number`.
    fn add_to(
        &self,
        fiscal_number: &str,
        inn: &str,
        key_path: &Path,
        password: &str,
        flags: &[&str],
    ) -> Output {
        let config = self.config();
        let mut args = vec![
            "admin",
            "add-operator",
            "--config",
            &config,
            "--inn",
            inn,
            "--name",
            NAME,
            "--key-path",
            key_path.to_str().unwrap(),
            "--fn",
            fiscal_number,
        ];
        args.extend_from_slice(flags);
        let mut child = Command::new(env!("CARGO_BIN_EXE_prro"))
            .args(&args)
            .env("RUST_LOG", "error")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the prro binary must start");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{password}\n").as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// The active operators: (operator_id, key_path); and the count of the audit rows of a
    /// registration.
    async fn written(&self) -> (Vec<(String, String)>, i64) {
        let (main, secure) = Self::pools(self.dir.path()).await;
        let ops: Vec<(String, String)> = sqlx::query_as(
            "SELECT operator_id, key_path FROM operators WHERE is_active = 1 ORDER BY id",
        )
        .fetch_all(&secure)
        .await
        .unwrap();
        let audit: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE event_type LIKE 'ADMIN_OPERATOR%'",
        )
        .fetch_one(&main)
        .await
        .unwrap();
        secure.close().await;
        main.close().await;
        (ops, audit)
    }

    async fn switch_the_ca_off(&self) {
        let (main, secure) = Self::pools(self.dir.path()).await;
        sqlx::query("UPDATE ca_endpoints SET enabled = 0")
            .execute(&main)
            .await
            .unwrap();
        secure.close().await;
        main.close().await;
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// The first line on stdout — the token line — after checking it carries nothing private: no
/// password, no path, no name, no full tax number.
fn token_line(o: &Output, key_path: &Path) -> String {
    let out = stdout(o);
    let line = out.lines().next().unwrap_or_default().to_string();
    assert!(
        line.starts_with("ADD_OPERATOR_OUTCOME "),
        "the first stdout line is the token line: {out}{}",
        stderr(o)
    );
    for private in [
        PASSWORD,
        KEY_ONLY_PFX_PASSWORD,
        NAME,
        CASHIER,
        SOMEONE_ELSE,
        key_path.to_str().unwrap(),
        key_path.file_name().unwrap().to_str().unwrap(),
    ] {
        assert!(
            !line.contains(private),
            "{private:?} in the token line: {line}"
        );
    }
    line
}

const CODES: [&str; 1] = ["--outcome-codes"];

// ── the successes ──────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_dry_run_checks_the_key_and_writes_nothing() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));

    let out = s.add(CASHIER, &key, PASSWORD, &["--dry-run", "--outcome-codes"]);

    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME WOULD_REGISTER valid_to=2049-12-31"
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("ADMIN_OPERATOR_WOULD_REGISTER OK fiscal_number=4000000001"));
    assert!(!stdout(&out).contains("ADMIN_OPERATOR_REGISTERED"));
    assert!(
        stderr(&out).contains("key opened; certificate valid until 2049-12-31T23:59:59Z"),
        "{}",
        stderr(&out)
    );
    assert_eq!(s.written().await, (vec![], 0), "nothing is written");
}

#[tokio::test]
async fn registered_and_a_re_run_with_if_absent_is_the_same_key_and_changes_nothing() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));

    let out = s.add(CASHIER, &key, PASSWORD, &["--if-absent", "--outcome-codes"]);
    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME REGISTERED valid_to=2049-12-31"
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("ADMIN_OPERATOR_REGISTERED OK fiscal_number=4000000001"));
    assert!(
        stderr(&out).contains("key opened; certificate valid until 2049-12-31T23:59:59Z"),
        "{}",
        stderr(&out)
    );
    let first = s.written().await;
    assert_eq!(
        first.0,
        vec![(CASHIER.to_string(), key.display().to_string())]
    );
    assert_eq!(first.1, 2, "ATTEMPTED + REGISTERED");

    let again = s.add(CASHIER, &key, PASSWORD, &["--if-absent", "--outcome-codes"]);

    assert_eq!(
        token_line(&again, &key),
        "ADD_OPERATOR_OUTCOME ALREADY_SAME_KEY valid_to=2049-12-31"
    );
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    assert!(stdout(&again).contains(
        "ADMIN_OPERATOR_ALREADY_REGISTERED OK fiscal_number=4000000001 (with this key; nothing \
         was changed)"
    ));
    assert_eq!(s.written().await, first, "a re-run changes nothing");
}

// ── on the register already ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn without_if_absent_a_cashier_on_the_register_is_already_registered_80() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));
    assert_eq!(s.add(CASHIER, &key, PASSWORD, &[]).status.code(), Some(0));
    let before = s.written().await;

    let out = s.add(CASHIER, &key, PASSWORD, &CODES);

    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME ALREADY_REGISTERED"
    );
    assert_eq!(out.status.code(), Some(80), "{}", stderr(&out));
    assert!(stderr(&out).contains("already an active operator"));
    assert_eq!(s.written().await, before);
}

#[tokio::test]
async fn with_if_absent_a_cashier_with_another_key_is_left_as_is_81() {
    let s = Stand::new("test").await;
    let present = s.key_file("present.jks", &key(None));
    let offered = s.key_file("offered.jks", &key(Some(CASHIER)));
    assert_eq!(
        s.add(CASHIER, &present, PASSWORD, &[]).status.code(),
        Some(0)
    );
    let before = s.written().await;

    let out = s.add(
        CASHIER,
        &offered,
        PASSWORD,
        &["--if-absent", "--outcome-codes"],
    );

    assert_eq!(
        token_line(&out, &offered),
        "ADD_OPERATOR_OUTCOME ALREADY_OTHER_KEY"
    );
    assert_eq!(out.status.code(), Some(81), "{}", stderr(&out));
    assert!(stderr(&out).contains("with another key — left as is"));
    assert_eq!(s.written().await, before, "his key is not changed");
}

// ── the key ────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_missing_key_file_is_82() {
    let s = Stand::new("test").await;
    let absent = s.dir.path().join("keys-are-not-here").join("cashier.jks");

    let out = s.add(
        CASHIER,
        &absent,
        PASSWORD,
        &["--if-absent", "--outcome-codes"],
    );

    assert_eq!(
        token_line(&out, &absent),
        "ADD_OPERATOR_OUTCOME KEY_FILE_MISSING"
    );
    assert_eq!(out.status.code(), Some(82), "{}", stderr(&out));
    assert_eq!(s.written().await, (vec![], 0));
}

#[tokio::test]
async fn a_key_that_does_not_open_with_the_password_is_83() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));

    let out = s.add(CASHIER, &key, "Not-The-Password-11", &CODES);

    let line = token_line(&out, &key);
    assert_eq!(
        line,
        "ADD_OPERATOR_OUTCOME KEY_DOES_NOT_OPEN reason=WrongPassword"
    );
    assert!(!line.contains("Not-The-Password-11"), "{line}");
    assert_eq!(out.status.code(), Some(83), "{}", stderr(&out));
    assert!(stderr(&out).contains("the key cannot be opened (WrongPassword)"));
    assert_eq!(s.written().await, (vec![], 0));
}

#[tokio::test]
async fn an_expired_key_is_84_with_its_end_date() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &cashier_jks(PASSWORD));

    let out = s.add(CASHIER, &key, PASSWORD, &["--dry-run", "--outcome-codes"]);

    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME CERTIFICATE_EXPIRED valid_to=2023-11-14"
    );
    assert_eq!(out.status.code(), Some(84), "{}", stderr(&out));
    assert!(stderr(&out).contains("the key's certificate expired on 2023-11-14T22:13:20Z"));
}

#[tokio::test]
async fn a_key_issued_to_another_person_is_85_by_the_last_four_digits() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(SOMEONE_ELSE)));

    for flags in [
        &["--dry-run", "--outcome-codes"][..],
        &["--if-absent", "--outcome-codes"][..],
    ] {
        let out = s.add(CASHIER, &key, PASSWORD, flags);

        assert_eq!(
            token_line(&out, &key),
            "ADD_OPERATOR_OUTCOME KEY_OF_ANOTHER_PERSON holder_last4=7654",
            "{flags:?}"
        );
        assert_eq!(out.status.code(), Some(85), "{flags:?}: {}", stderr(&out));
        assert!(stderr(&out).contains("OPERATOR_KEY_OF_ANOTHER_PERSON"));
        assert!(!stderr(&out).contains(SOMEONE_ELSE) && !stderr(&out).contains(CASHIER));
    }
    assert_eq!(s.written().await, (vec![], 0));
}

#[tokio::test]
async fn a_key_without_its_certificate_a_dry_run_asks_no_ca_and_the_real_run_is_86_without_one() {
    let s = Stand::new("test").await;
    // A CA request now fails at once (no address) — and would show as NO_CERTIFICATE.
    s.switch_the_ca_off().await;
    let key = s.key_file("cashier.pfx", KEY_ONLY_PFX);

    let dry = s.add(
        CASHIER,
        &key,
        KEY_ONLY_PFX_PASSWORD,
        &["--dry-run", "--outcome-codes"],
    );

    assert_eq!(
        token_line(&dry, &key),
        "ADD_OPERATOR_OUTCOME WOULD_REGISTER certificate=from-ca"
    );
    assert_eq!(dry.status.code(), Some(0), "{}", stderr(&dry));
    assert!(stderr(&dry).contains("the real run fetches it from the CA"));

    let real = s.add(CASHIER, &key, KEY_ONLY_PFX_PASSWORD, &CODES);

    assert_eq!(
        token_line(&real, &key),
        "ADD_OPERATOR_OUTCOME NO_CERTIFICATE"
    );
    assert_eq!(real.status.code(), Some(86), "{}", stderr(&real));
    assert!(stderr(&real).contains("could not be fetched from the CA"));
    assert_eq!(
        s.key_files(),
        vec!["cashier.pfx"],
        "nothing saved beside it"
    );
    assert_eq!(s.written().await, (vec![], 0));
}

/// A CA that answers every certificate request with `0` (the key's own certificate) — the same
/// kind of stand-in `key_without_certificate.rs` uses; everything else it is asked fails the
/// test.
struct Ca(Vec<u8>);

#[async_trait]
impl CryptoProvider for Ca {
    async fn sign_cms_detached(
        &self,
        _: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        panic!("a registration must not sign")
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        panic!("a registration must not verify")
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        panic!("a registration must not decrypt")
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: Duration,
    ) -> Result<CertDer, CryptoError> {
        Ok(CertDer(self.0.clone()))
    }
}

/// The real run of `add-operator --if-absent --outcome-codes` (the path `add_operator_outcome`)
/// with a key file that carries no certificate: it is fetched from the CA, saved beside the key,
/// and the cashier is registered with it. (The CA can be stood in only below the binary, which
/// talks to the real CAs.)
#[tokio::test]
async fn a_key_without_its_certificate_gets_it_from_the_ca_and_the_cashier_is_registered() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.pfx", KEY_ONLY_PFX);
    let (main, secure) = Stand::pools(s.dir.path()).await;

    let outcome = prro::admin::add_operator_outcome(
        &main,
        &secure,
        &Ca(KEY_ONLY_CERT.to_vec()),
        &prro::runtime::key_loader::JksOperatorKeyLoader,
        prro::admin::AddOperatorInput {
            operator_id: CASHIER.into(),
            name: NAME.into(),
            key_path: key.display().to_string(),
            fiscal_number: FN.into(),
            password: zeroize::Zeroizing::new(KEY_ONLY_PFX_PASSWORD.as_bytes().to_vec()),
        },
        chrono::Utc::now(),
        None,
        prro::admin::AddOperatorOptions {
            if_absent: true,
            ..Default::default()
        },
    )
    .await;
    secure.close().await;
    main.close().await;

    assert_eq!(
        outcome.token_line(false),
        "ADD_OPERATOR_OUTCOME REGISTERED valid_to=2049-12-31 certificate=fetched"
    );
    assert_eq!(
        s.key_files(),
        vec!["cashier.cer", "cashier.pfx"],
        "the certificate is kept beside the key"
    );
    assert_eq!(
        s.written().await,
        (vec![(CASHIER.to_string(), key.display().to_string())], 2)
    );
}

// ── the register ───────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_register_not_on_this_gateway_is_87() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));
    let config = s.config();

    let mut child = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args([
            "admin",
            "add-operator",
            "--config",
            &config,
            "--inn",
            CASHIER,
            "--name",
            NAME,
            "--key-path",
            key.to_str().unwrap(),
            "--fn",
            "4000000009",
            "--dry-run",
            "--outcome-codes",
        ])
        .env("RUST_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{PASSWORD}\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();

    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME REGISTER_UNKNOWN"
    );
    assert_eq!(out.status.code(), Some(87), "{}", stderr(&out));
    assert!(stderr(&out).contains("\"4000000009\" not registered in fiscal_number_config"));
}

#[tokio::test]
async fn test_register_only_refuses_a_production_register_88() {
    let s = Stand::new("prod").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));

    let out = s.add(
        CASHIER,
        &key,
        PASSWORD,
        &["--test-register-only", "--outcome-codes"],
    );

    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME REGISTER_NOT_TEST"
    );
    assert_eq!(out.status.code(), Some(88), "{}", stderr(&out));
    assert!(stderr(&out).contains("is a production register"));
    assert_eq!(s.written().await, (vec![], 0));

    // Without the flag, the production register takes him.
    let out = s.add(CASHIER, &key, PASSWORD, &CODES);
    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME REGISTERED valid_to=2049-12-31"
    );
}

#[tokio::test]
async fn test_register_only_lets_a_test_register_through() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));

    let out = s.add(
        CASHIER,
        &key,
        PASSWORD,
        &["--test-register-only", "--outcome-codes"],
    );

    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME REGISTERED valid_to=2049-12-31"
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

// ── the input, where it runs, the plain codes ──────────────────────────────────────────────

#[tokio::test]
async fn an_empty_password_is_invalid_input_64() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));

    let out = s.add(CASHIER, &key, "", &CODES);

    assert_eq!(token_line(&out, &key), "ADD_OPERATOR_OUTCOME INVALID_INPUT");
    assert_eq!(out.status.code(), Some(64), "{}", stderr(&out));
}

#[tokio::test]
async fn beside_the_running_gateway_the_token_line_says_so() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));
    let db = s.dir.path().join("main.db");
    let _main_lock = prro::runtime::singleton::acquire(&db).expect("the service's main lock");
    let _serving = prro::runtime::singleton::acquire_serving(&db).expect("the service's mark");

    let out = s.add(CASHIER, &key, PASSWORD, &["--if-absent", "--outcome-codes"]);

    assert_eq!(
        token_line(&out, &key),
        "ADD_OPERATOR_OUTCOME REGISTERED valid_to=2049-12-31 service=running"
    );
    assert!(stderr(&out).contains("the gateway is running"));
}

#[tokio::test]
async fn without_outcome_codes_the_new_flags_keep_the_plain_output_and_codes() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));
    let absent = s.dir.path().join("keys").join("absent.jks");

    let dry = s.add(CASHIER, &key, PASSWORD, &["--dry-run"]);
    assert_eq!(dry.status.code(), Some(0), "{}", stderr(&dry));
    assert_eq!(
        stdout(&dry).lines().next(),
        Some(
            "ADMIN_OPERATOR_WOULD_REGISTER OK fiscal_number=4000000001 (dry run: nothing was \
             written)"
        )
    );

    let missing = s.add(CASHIER, &absent, PASSWORD, &["--if-absent"]);
    assert_eq!(missing.status.code(), Some(64), "{}", stderr(&missing));
    assert!(!stdout(&missing).contains("ADD_OPERATOR_OUTCOME"));
    assert!(stderr(&missing).contains("the key cannot be opened (FileNotFound)"));
    assert_eq!(s.written().await, (vec![], 0));
}

// ── each new flag alone selects the new path; none of them keeps the command as it was ─────

/// Without any of the four new flags `add-operator` is the command it was before they came: it
/// opens the key FIRST (certificate, loader, holder) and only then looks at the register and at
/// the cashiers already on it. The new path looks at the register and the cashiers first, so the
/// same refusal would read differently — this pins the old order.
#[tokio::test]
async fn plain_add_operator_still_opens_the_key_before_it_looks_at_the_register() {
    let s = Stand::new("test").await;
    let good = s.key_file("cashier.jks", &key(Some(CASHIER)));
    let absent = s.dir.path().join("keys").join("absent.jks");

    // A register not on this gateway, and a key file that is not there: the key is refused.
    let out = s.add_to("4000000009", CASHIER, &absent, PASSWORD, &[]);
    assert_eq!(out.status.code(), Some(64), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("the key cannot be opened (FileNotFound)"),
        "the key is checked before the register: {}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("not registered in fiscal_number_config"));

    // A cashier already on the register, his key given again with a mistyped password: the key
    // is refused, not the duplicate.
    assert_eq!(s.add(CASHIER, &good, PASSWORD, &[]).status.code(), Some(0));
    let before = s.written().await;
    let out = s.add(CASHIER, &good, "Mistyped-Pass-00", &[]);
    assert_eq!(out.status.code(), Some(64), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("the key cannot be opened (WrongPassword)"),
        "the key is checked before the cashiers on the register: {}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("already an active operator"));
    assert!(!stdout(&out).contains("ADD_OPERATOR_OUTCOME"));
    assert_eq!(s.written().await, before);
}

/// `--if-absent` alone (no `--outcome-codes`): a cashier already on the register with this key
/// is a success with nothing changed — where plain `add-operator` refuses him (exit 64).
#[tokio::test]
async fn if_absent_alone_leaves_a_cashier_with_this_key_as_he_is_and_succeeds() {
    let s = Stand::new("test").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));
    assert_eq!(s.add(CASHIER, &key, PASSWORD, &[]).status.code(), Some(0));
    let before = s.written().await;

    let out = s.add(CASHIER, &key, PASSWORD, &["--if-absent"]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out).lines().next(),
        Some(
            "ADMIN_OPERATOR_ALREADY_REGISTERED OK fiscal_number=4000000001 (with this key; \
             nothing was changed)"
        )
    );
    assert_eq!(s.written().await, before);
}

/// `--test-register-only` alone (no `--outcome-codes`): a production register is refused before
/// anything is written — where plain `add-operator` registers the cashier there.
#[tokio::test]
async fn test_register_only_alone_refuses_a_production_register_and_writes_nothing() {
    let s = Stand::new("prod").await;
    let key = s.key_file("cashier.jks", &key(Some(CASHIER)));

    let out = s.add(CASHIER, &key, PASSWORD, &["--test-register-only"]);

    assert_eq!(out.status.code(), Some(64), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("is a production register, and --test-register-only was given"),
        "{}",
        stderr(&out)
    );
    assert!(!stdout(&out).contains("ADMIN_OPERATOR_REGISTERED"));
    assert_eq!(s.written().await, (vec![], 0));
}
