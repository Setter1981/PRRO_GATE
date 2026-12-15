//! A fake WebCheck folder for the `import-webcheck-operators` tests — `<folder>/DB/<register>.db`
//! with WebCheck's `OPERATORS` table (its DDL), a `backuplog` table that repeats the stored
//! passwords inside SQL text as WebCheck's triggers do (the import must never read it) and a
//! `SHIFTS` table. The stored password is obfuscated the way WebCheck stores it — written here
//! from the format, independently of the gateway's decoder. Keys are JKS containers built with
//! `admin_ui_write_common::jks` around the repository's test certificates. Every name and tax
//! number is invented.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use sqlx::{ConnectOptions, Connection};

/// The repository's test signing certificate, valid until 2049-12-31; no tax number in it.
pub const VALID_CERT: &[u8] =
    include_bytes!("../../../prro_crypto/tests/fixtures/test_key40a0.cer");
/// A key-only container (no certificate inside) — its certificate is [`VALID_CERT`].
pub const KEY_ONLY_PFX: &[u8] =
    include_bytes!("../../../prro_crypto/tests/fixtures/test_key40a0.pfx");
pub const KEY_ONLY_PFX_PASSWORD: &str = "password";

/// WebCheck's obfuscation of the password bytes `bytes` (the PC's ANSI code page) with the four
/// "random" digits `salt`: three decimal digits per byte, each digit moved up by
/// `length + position + 3` (mod 10), the salt appended, the whole reversed.
pub fn obfuscate(bytes: &[u8], salt: &str) -> String {
    let digits: Vec<u32> = bytes
        .iter()
        .flat_map(|b| format!("{b:03}").chars().collect::<Vec<_>>())
        .map(|c| c.to_digit(10).unwrap())
        .collect();
    let len = digits.len() as u32;
    let mut text: String = digits
        .iter()
        .enumerate()
        .map(|(i, d)| char::from_digit((d + len + i as u32 + 3) % 10, 10).unwrap())
        .collect();
    text.push_str(salt);
    text.chars().rev().collect()
}

/// `password` (ASCII) as WebCheck stores it.
pub fn stored(password: &str) -> String {
    assert!(password.is_ascii());
    obfuscate(password.as_bytes(), "4817")
}

/// One row of `OPERATORS`, `keypass` as stored.
pub struct Row {
    pub name: String,
    pub key_path: String,
    pub keypass: String,
    pub inn: String,
}

impl Row {
    /// A cashier whose password WebCheck stores in its obfuscated form.
    pub fn new(name: &str, key_path: &Path, password: &str, inn: &str) -> Self {
        Self {
            name: name.into(),
            key_path: key_path.display().to_string(),
            keypass: stored(password),
            inn: inn.into(),
        }
    }
}

/// `<webcheck_dir>/DB/<register>.db` with `rows`; returns its path. Closed when this returns
/// (rollback journal: nothing is left beside it).
pub async fn write_register(webcheck_dir: &Path, register: &str, rows: &[Row]) -> PathBuf {
    let db_dir = webcheck_dir.join("DB");
    std::fs::create_dir_all(&db_dir).unwrap();
    let path = db_dir.join(format!("{register}.db"));
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    for ddl in [
        "CREATE TABLE OPERATORS (ID INTEGER PRIMARY KEY AUTOINCREMENT, \
         OPERATORNAME VARCHAR(256), KEYPATH VARCHAR(256), KEYPASS VARCHAR(256), \
         INN VARCHAR(256))",
        "CREATE TABLE backuplog (ID INTEGER PRIMARY KEY AUTOINCREMENT, tobackup TEXT)",
        "CREATE TABLE SHIFTS (ID INTEGER PRIMARY KEY AUTOINCREMENT, SHIFTID INTEGER, \
         ODRFO VARCHAR(12), ONAME VARCHAR(200))",
    ] {
        sqlx::query(ddl).execute(&mut conn).await.unwrap();
    }
    for r in rows {
        sqlx::query(
            "INSERT INTO OPERATORS (OPERATORNAME, KEYPATH, KEYPASS, INN) VALUES (?, ?, ?, ?)",
        )
        .bind(&r.name)
        .bind(&r.key_path)
        .bind(&r.keypass)
        .bind(&r.inn)
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query("INSERT INTO backuplog (tobackup) VALUES (?)")
            .bind(format!(
                "insert or replace INTO OPERATORS (OPERATORNAME,KEYPATH,KEYPASS,INN) VALUES \
                 ('{}','{}','{}','{}')",
                r.name, r.key_path, r.keypass, r.inn
            ))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    conn.close().await.unwrap();
    path
}

/// A database file of `register` that is not WebCheck's: it has no `OPERATORS` table.
pub async fn write_foreign_database(webcheck_dir: &Path, register: &str) -> PathBuf {
    let db_dir = webcheck_dir.join("DB");
    std::fs::create_dir_all(&db_dir).unwrap();
    let path = db_dir.join(format!("{register}.db"));
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE backuplog (ID INTEGER PRIMARY KEY AUTOINCREMENT, tobackup TEXT)")
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    path
}

/// A key file `name` in `dir` holding `bytes`.
pub fn key_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// A JKS opened by `password`, certificate valid until 2049-12-31.
pub fn valid_key(password: &str) -> Vec<u8> {
    crate::admin_ui_write_common::jks(
        &crate::admin_ui_write_common::param_d(),
        password,
        &[VALID_CERT.to_vec()],
    )
}

/// A JKS opened by `password`, certificate expired on 2023-11-14.
pub fn expired_key(password: &str) -> Vec<u8> {
    crate::admin_ui_write_common::cashier_jks(password)
}

/// The names of the files in `dir`, sorted.
pub fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A config file over a fresh pair of gateway databases in `dir`.
pub fn write_config(dir: &Path) -> PathBuf {
    let slashes = |p: PathBuf| p.display().to_string().replace('\\', "/");
    let cfg = dir.join("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
            slashes(dir.join("main.db")),
            slashes(dir.join("secure.db")),
        ),
    )
    .unwrap();
    cfg
}

/// The gateway's databases (migrated) with register `fiscal_number` in `fiscal_mode`
/// (`test` / `prod`); closed again.
pub async fn add_register(dir: &Path, fiscal_number: &str, fiscal_mode: &str) {
    let main = prro::db::open_pool(&dir.join("main.db")).await.unwrap();
    let secure = prro::db::open_secure_pool(&dir.join("secure.db"))
        .await
        .unwrap();
    let new = prro::admin_w4_z0::AddFnArgs {
        fiscal_number: fiscal_number.into(),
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
}

/// Both gateway databases, opened for looking (migrations already applied).
pub async fn gateway(dir: &Path) -> (sqlx::SqlitePool, sqlx::SqlitePool) {
    (
        prro::db::open_pool(&dir.join("main.db")).await.unwrap(),
        prro::db::open_secure_pool(&dir.join("secure.db"))
            .await
            .unwrap(),
    )
}

/// The active operators of `fiscal_number`: (operator_id, name, key_path, is_primary).
pub async fn operators(
    secure: &sqlx::SqlitePool,
    fiscal_number: &str,
) -> Vec<(String, String, String, bool)> {
    sqlx::query_as(
        "SELECT operator_id, name, key_path, is_primary FROM operators \
         WHERE fiscal_number = ? AND is_active = 1 ORDER BY id",
    )
    .bind(fiscal_number)
    .fetch_all(secure)
    .await
    .unwrap()
}

/// One audit row: (event_type, entity_id, actor, payload).
pub type AuditRow = (String, String, Option<String>, Option<String>);

/// Every audit row.
pub async fn audit(main: &sqlx::SqlitePool) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT event_type, entity_id, actor, event_payload_json FROM audit_log ORDER BY audit_id",
    )
    .fetch_all(main)
    .await
    .unwrap()
}

/// add-operator's own audit rows: they name the cashier by his tax number in `operator_id` — the
/// gateway's identity of him, as for every `add-operator` (only `audit_log` may carry it).
pub const ADD_OPERATOR_ROWS: [&str; 2] = [
    "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED",
    "ADMIN_OPERATOR_REGISTERED",
];

/// No password — as typed, nor as WebCheck stores it — in any of `texts` or `audit_rows`; no
/// full tax number in any of `texts`, nor in any audit row except the `operator_id` field of
/// [`ADD_OPERATOR_ROWS`].
pub fn assert_no_secrets(
    texts: &[(&str, &str)],
    audit_rows: &[AuditRow],
    passwords: &[&str],
    tax_numbers: &[&str],
) {
    let secrets: Vec<String> = passwords
        .iter()
        .flat_map(|p| [p.to_string(), stored(p)])
        .collect();
    for (what, text) in texts {
        for s in &secrets {
            assert!(
                !text.contains(s.as_str()),
                "{what} carries a password: {text}"
            );
        }
        for t in tax_numbers {
            assert!(
                !text.contains(t),
                "{what} carries the full tax number {t}: {text}"
            );
        }
    }
    for (event, entity, actor, payload) in audit_rows {
        let row = format!("{event} {entity} {actor:?} {payload:?}");
        for s in &secrets {
            assert!(
                !row.contains(s.as_str()),
                "an audit row carries a password: {row}"
            );
        }
        let mut rest: serde_json::Value = payload
            .as_deref()
            .map(|p| serde_json::from_str(p).unwrap())
            .unwrap_or(serde_json::Value::Null);
        if ADD_OPERATOR_ROWS.contains(&event.as_str()) {
            rest.as_object_mut().unwrap().remove("operator_id");
        }
        let rest = format!("{event} {entity} {actor:?} {rest}");
        for t in tax_numbers {
            assert!(
                !rest.contains(t),
                "an audit row carries the full tax number {t}: {rest}"
            );
        }
    }
}
