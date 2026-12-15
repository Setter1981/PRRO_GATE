//! `prro admin import-webcheck-operators` through the REAL binary (`CARGO_BIN_EXE_prro`), as the
//! operator runs it on the shop's PC: its stdout (where its `tracing` log goes too, here at
//! TRACE), its stderr and its exit code, over a fake WebCheck folder (`webcheck_fake`).

mod admin_ui_common;
mod admin_ui_write_common;
mod webcheck_fake;

use std::path::Path;
use std::process::{Command, Output};

use webcheck_fake::*;

const FN: &str = "4000000001";
const WC: &str = "3000123456";
const WC_OTHER: &str = "3000654321";

const IVAN: &str = "2905117321";
const IVAN_PW: &str = "Sm3reka-Vesna-2468";
const PETRO: &str = "3112407654";
const PETRO_PW: &str = "Dnipro-Leleka-1357";
const PETRO_WRONG_PW: &str = "Wr0ng-Guess-Pass-31";

fn import(config: &Path, webcheck_dir: &Path, webcheck_fn: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(["admin", "import-webcheck-operators", "--config"])
        .arg(config)
        .args(["--fn", FN, "--webcheck-dir"])
        .arg(webcheck_dir)
        .args(["--webcheck-fn", webcheck_fn])
        .env("RUST_LOG", "trace")
        .env("NO_COLOR", "1")
        .output()
        .expect("the prro binary must start")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test]
async fn the_binary_imports_and_its_output_and_log_carry_no_password_and_no_full_tax_number() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    add_register(dir.path(), FN, "test").await;
    let keys = dir.path().join("keys");
    let ivan = key_file(&keys, "ivan.jks", &valid_key(IVAN_PW));
    let petro = key_file(&keys, "petro.jks", &valid_key(PETRO_PW));
    let webcheck = dir.path().join("WebCheck");
    write_register(
        &webcheck,
        WC,
        &[
            Row::new("Іваненко Іван", &ivan, IVAN_PW, IVAN),
            // The error path: the key does not open with the password in WebCheck.
            Row::new("Петренко Петро", &petro, PETRO_WRONG_PW, PETRO),
        ],
    )
    .await;

    let out = import(&config, &webcheck, WC);

    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains(
            "  imported      Іваненко Іван (…7321): key file exists, opens, valid until 2049-12-31"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "  skipped       Петренко Петро (…7654): key file exists, but the key does not open \
             with the password WebCheck holds"
        ),
        "{stdout}"
    );
    // Control: the binary's log was on and is in what was captured.
    assert!(
        stdout.contains("sqlx::query") && stdout.contains("FROM OPERATORS"),
        "{stdout}"
    );
    let (main, secure) = gateway(dir.path()).await;
    let ops = operators(&secure, FN).await;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].0, IVAN);
    let rows = audit(&main).await;
    assert!(rows
        .iter()
        .any(|r| r.0 == prro::webcheck_import::AUDIT_EVENT));
    assert_no_secrets(
        &[("stdout", &stdout), ("stderr", &stderr)],
        &rows,
        &[IVAN_PW, PETRO_PW, PETRO_WRONG_PW],
        &[IVAN, PETRO],
    );
}

#[tokio::test]
async fn the_binary_refuses_a_missing_database_by_its_register_without_listing_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    add_register(dir.path(), FN, "test").await;
    let keys = dir.path().join("keys");
    let ivan = key_file(&keys, "ivan.jks", &valid_key(IVAN_PW));
    let webcheck = dir.path().join("WebCheck");
    // Another register's database is there; the one asked for is not.
    write_register(
        &webcheck,
        WC_OTHER,
        &[Row::new("Іваненко Іван", &ivan, IVAN_PW, IVAN)],
    )
    .await;

    let out = import(&config, &webcheck, WC);

    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(66), "{stdout}{stderr}");
    assert!(
        stderr.contains(&format!(
            "prro admin import-webcheck-operators: WebCheck has no database of register {WC} in"
        )),
        "{stderr}"
    );
    assert!(!stderr.contains(WC_OTHER), "{stderr}");
    assert!(!stdout.contains(WC_OTHER), "{stdout}");
    let (main, secure) = gateway(dir.path()).await;
    assert!(operators(&secure, FN).await.is_empty());
    assert!(audit(&main)
        .await
        .iter()
        .all(|r| r.0 != prro::webcheck_import::AUDIT_EVENT));
}
