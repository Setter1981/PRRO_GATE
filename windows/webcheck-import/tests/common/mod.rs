//! A fake WebCheck folder — `<folder>/DB/<register>.db` with WebCheck's `OPERATORS` table (its
//! DDL), a `backuplog` table that repeats the stored passwords inside SQL text as WebCheck's
//! triggers do (the tool must never read it) and a `SHIFTS` table. The stored password is
//! obfuscated the way WebCheck stores it — written here from the format, independently of the
//! tool's decoder. And a fake gateway that answers each cashier as told and records the calls.
//! Every name, tax number, register number and password is invented.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use prro_webcheck_import::gateway::{Answer, Gateway, GatewayError, Outcome, Registration};
use prro_webcheck_import::import::{run, Request};

/// The gateway register.
pub const FN: &str = "4000000001";
/// The register's number in WebCheck (a test register: another number is allowed).
pub const WC: &str = "3000123456";
/// Another WebCheck register on the same PC.
pub const WC_OTHER: &str = "3000654321";

pub const IVAN: &str = "2905117321";
pub const IVAN_NAME: &str = "Іваненко Іван";
pub const IVAN_PW: &str = "Sm3reka-Vesna-2468";
pub const PETRO: &str = "3112407654";
pub const PETRO_NAME: &str = "Петренко Петро";
pub const PETRO_PW: &str = "Dnipro-Leleka-1357";
/// The other register's cashier.
pub const OLENA: &str = "2718281828";
pub const OLENA_NAME: &str = "Олененко Олена";
pub const OLENA_PW: &str = "Kalyna-Yavir-8642";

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

/// `<webcheck_dir>/DB/<file name>` with `rows`; returns its path. Closed when this returns
/// (rollback journal: nothing is left beside it).
pub fn write_database(webcheck_dir: &Path, file_name: &str, rows: &[Row]) -> PathBuf {
    let db_dir = webcheck_dir.join("DB");
    std::fs::create_dir_all(&db_dir).unwrap();
    let path = db_dir.join(file_name);
    let conn = rusqlite::Connection::open(&path).unwrap();
    for ddl in [
        "CREATE TABLE OPERATORS (ID INTEGER PRIMARY KEY AUTOINCREMENT, \
         OPERATORNAME VARCHAR(256), KEYPATH VARCHAR(256), KEYPASS VARCHAR(256), \
         INN VARCHAR(256))",
        "CREATE TABLE backuplog (ID INTEGER PRIMARY KEY AUTOINCREMENT, tobackup TEXT)",
        "CREATE TABLE SHIFTS (ID INTEGER PRIMARY KEY AUTOINCREMENT, SHIFTID INTEGER, \
         ODRFO VARCHAR(12), ONAME VARCHAR(200))",
    ] {
        conn.execute(ddl, []).unwrap();
    }
    for r in rows {
        conn.execute(
            "INSERT INTO OPERATORS (OPERATORNAME, KEYPATH, KEYPASS, INN) VALUES (?1, ?2, ?3, ?4)",
            [&r.name, &r.key_path, &r.keypass, &r.inn],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO backuplog (tobackup) VALUES (?1)",
            [format!(
                "insert or replace INTO OPERATORS (OPERATORNAME,KEYPATH,KEYPASS,INN) VALUES \
                 ('{}','{}','{}','{}')",
                r.name, r.key_path, r.keypass, r.inn
            )],
        )
        .unwrap();
    }
    conn.close().unwrap();
    path
}

/// WebCheck's database of `register`, `<webcheck_dir>/DB/<register>.db`.
pub fn write_register(webcheck_dir: &Path, register: &str, rows: &[Row]) -> PathBuf {
    write_database(webcheck_dir, &format!("{register}.db"), rows)
}

/// A database file of `register` that is not WebCheck's: it has no `OPERATORS` table.
pub fn write_foreign_database(webcheck_dir: &Path, register: &str) -> PathBuf {
    let db_dir = webcheck_dir.join("DB");
    std::fs::create_dir_all(&db_dir).unwrap();
    let path = db_dir.join(format!("{register}.db"));
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "CREATE TABLE backuplog (ID INTEGER PRIMARY KEY AUTOINCREMENT, tobackup TEXT)",
        [],
    )
    .unwrap();
    conn.close().unwrap();
    path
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

/// A shop's PC: WebCheck's folder and a folder for key files (the tool never opens them).
pub struct Pc {
    pub dir: tempfile::TempDir,
}

impl Pc {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }
    pub fn webcheck(&self) -> PathBuf {
        self.dir.path().join("WebCheck")
    }
    pub fn key(&self, name: &str) -> PathBuf {
        self.dir.path().join("keys").join(name)
    }
    /// WebCheck register `WC` with Ivan and Petro.
    pub fn two_cashiers(&self) {
        write_register(
            &self.webcheck(),
            WC,
            &[
                Row::new(IVAN_NAME, &self.key("ivan.jks"), IVAN_PW, IVAN),
                Row::new(PETRO_NAME, &self.key("petro.jks"), PETRO_PW, PETRO),
            ],
        );
    }
    pub fn request(&self, webcheck_fn: &str) -> Request {
        Request {
            fiscal_number: FN.into(),
            webcheck_dir: self.webcheck(),
            webcheck_fn: webcheck_fn.into(),
            only_inn: Vec::new(),
            dry_run: false,
        }
    }
}

/// `outcome`, beside no running gateway.
pub fn answer(outcome: Outcome) -> Result<Answer, GatewayError> {
    Ok(Answer {
        outcome,
        service_running: false,
    })
}

pub fn registered() -> Outcome {
    Outcome::Registered {
        valid_to: Some("2049-12-31".into()),
    }
}

/// A gateway that answers each cashier (by tax number) as told — `REGISTERED` otherwise — and
/// records every call with the password it was given.
#[derive(Default)]
pub struct FakeGateway {
    pub answers: HashMap<String, Result<Answer, GatewayError>>,
    pub calls: Vec<(Registration, Vec<u8>)>,
}

impl FakeGateway {
    pub fn answering(answers: &[(&str, Outcome)]) -> Self {
        Self {
            answers: answers
                .iter()
                .map(|(inn, o)| (inn.to_string(), answer(o.clone())))
                .collect(),
            calls: Vec::new(),
        }
    }
    /// The tax numbers it was asked about, in order.
    pub fn asked(&self) -> Vec<String> {
        self.calls.iter().map(|(r, _)| r.inn.clone()).collect()
    }
}

impl Gateway for FakeGateway {
    fn add_operator(
        &mut self,
        registration: &Registration,
        password: &[u8],
    ) -> Result<Answer, GatewayError> {
        self.calls.push((registration.clone(), password.to_vec()));
        self.answers
            .get(&registration.inn)
            .cloned()
            .unwrap_or_else(|| answer(registered()))
    }
}

/// What a run printed and returned.
pub struct Run {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Run {
    /// `text` is one whole line of stdout.
    pub fn line(&self, text: &str) {
        assert!(
            self.out.lines().any(|l| l == text),
            "no line {text:?} in:\n{}{}",
            self.out,
            self.err
        );
    }
}

pub fn run_with(request: &Request, gateway: &mut FakeGateway) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(request, gateway, &mut out, &mut err);
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

/// No password — as typed, nor as WebCheck stores it — and no full tax number in any of
/// `texts`.
pub fn assert_no_secrets(texts: &[(&str, &str)], passwords: &[&str], tax_numbers: &[&str]) {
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
}
