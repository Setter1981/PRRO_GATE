//! `prro admin import-webcheck-operators` — the cashiers of ONE WebCheck register, with the key
//! files and key passwords WebCheck already holds, registered on a gateway register (operator
//! decision 2026-12-15: on the parallel run and at migration the gateway works with the SAME
//! cashier keys and passwords as the shop's WebCheck, taken from WebCheck's database on that PC,
//! so nobody types them; only the registers the operator names are moved).
//!
//! ## What is read — and nothing else
//!
//! ONE file: `<WebCheck folder>\DB\<register>.db`, the name WebCheck gives a register's database
//! (`<My Documents>\WebCheck\DB\<fiscal number>.db`, the default of its per-register path).
//! It is opened read-only AND immutable: no lock, no journal, nothing created beside it — WebCheck
//! may be running. ONE statement runs on it, [`OPERATORS_QUERY`]. Never another table (its
//! `backuplog` repeats the passwords inside SQL text), never another file: not WebCheck's
//! settings, not the test-server copy `<register>_TS.db`, not another register's database. The
//! folder is never listed; a missing database is a refusal that names the register.
//!
//! ## WebCheck's password column
//!
//! `KEYPASS` holds the password reversibly obfuscated by WebCheck (each byte of the password in
//! the PC's ANSI code page written as three decimal digits; every digit moved up by its position
//! plus the length plus three, modulo 10; four random digits appended; the whole reversed).
//! [`webcheck_password`] undoes that; a value that is not in that form is taken as written.
//!
//! ## `R…` rows
//!
//! A row whose `INN` is `R<tax number>` is WebCheck's DEFERRED key of that cashier ("Відкладений
//! ключ"): a renewed key waiting in WebCheck until the cashier's current certificate is about to
//! end, when WebCheck itself copies it over the cashier's row at a shift open. It is not a
//! cashier and is never imported — neither as a cashier nor as his key (the gateway's own renewal
//! switches at once when he has no shift open, earlier than WebCheck would, and the new key may
//! not yet be registered at the tax service). The import names it in one line.
//!
//! ## Each cashier
//!
//! The key is opened with the service's loader (a key-only container first gets its certificate
//! from the CA, as `add-operator` does), must be valid now, and its certificate's holder must be
//! this cashier where the certificate names one. Then he is registered through
//! [`crate::admin::register_operator`] — THE function of `add-operator` and of the admin page, so
//! the audit rows, the defaults bootstrap, the primary selection and the stored password are
//! identical. A cashier already on the register with the same key is left as is (a re-run changes
//! nothing). A cashier who cannot be imported is skipped with the reason; the rest go on.
//!
//! ## Secrets
//!
//! The password lives in [`Zeroizing`] buffers from the row to the loader and the protected store
//! and nowhere else: it is never printed, logged, put into an audit payload or an error. A key
//! path is printed only as "exists / missing"; a tax number only as its last four digits. This
//! module emits no `tracing` events.

use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use zeroize::Zeroizing;

use crate::admin::{open_operator_key, register_operator, AddOperatorInput, KeyRefusal};
use crate::crypto::CryptoProvider;
use crate::db::models::enums::{FiscalMode, Severity};
use crate::db::repositories::{audit_log, fiscal_number_config, operators};
use crate::runtime::bindings::OperatorKeyLoader;
use crate::runtime::coding::Coding;

/// The audit row of an import (not of a dry run).
pub const AUDIT_EVENT: &str = "ADMIN_OPERATORS_IMPORTED_FROM_WEBCHECK";

/// The one statement run on WebCheck's database.
pub const OPERATORS_QUERY: &str = "SELECT OPERATORNAME, KEYPATH, KEYPASS, INN FROM OPERATORS";

const COMMAND: &str = "prro admin import-webcheck-operators";

const NO_TAX_NUMBER: &str = "WebCheck holds no tax number for this cashier";
const NO_NAME: &str = "WebCheck holds no name for this cashier";
const NO_PASSWORD: &str = "WebCheck holds no readable key password for this cashier";
const KEY_FILE_MISSING: &str = "key file missing";
const KEY_DOES_NOT_OPEN: &str =
    "key file exists, but the key does not open with the password WebCheck holds";
const NO_CERTIFICATE: &str = "key file exists and opens, but it carries no certificate and the \
     certificate could not be fetched from the CA";
const OTHER_KEY: &str = "on the gateway already, with another key — left as is \
     (renew-operator-key gives him a new one)";
const DEFERRED_KEY_NOTE: &str = "WebCheck holds a deferred (renewed) key of this cashier — not \
     imported: WebCheck itself switches to it when his current key is about to end; when it has, \
     give it to the gateway with renew-operator-key";

/// Where WebCheck keeps the database of register `register`.
pub fn database_path(webcheck_dir: &Path, register: &str) -> PathBuf {
    webcheck_dir.join("DB").join(format!("{register}.db"))
}

/// The key password of a WebCheck `KEYPASS` value, as UTF-8 text (what `add-operator` gets when
/// the password is typed). `None`: no password, or one that cannot be read.
pub fn webcheck_password(stored: &str) -> Option<Zeroizing<Vec<u8>>> {
    let stored = stored.trim();
    let text: Zeroizing<String> = match deobfuscate(stored) {
        // WebCheck took the password's bytes in the PC's ANSI code page (Windows-1251 on a
        // Ukrainian Windows); ASCII is the same in it.
        Some(ansi) => Zeroizing::new(crate::xml::cp1251::decode(&ansi)?),
        None => Zeroizing::new(stored.to_string()),
    };
    // WebCheck trims the password when it stores it and when it uses it.
    let password = text.trim();
    if password.is_empty() {
        return None;
    }
    Some(Zeroizing::new(password.as_bytes().to_vec()))
}

/// The bytes behind WebCheck's obfuscated form, or `None` when `s` is not in that form.
fn deobfuscate(s: &str) -> Option<Zeroizing<Vec<u8>>> {
    let digits = s.as_bytes();
    if digits.len() < 7
        || !(digits.len() - 4).is_multiple_of(3)
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    // The four random digits are in front once the whole is reversed: drop them, reverse back.
    let mut shifted: Zeroizing<Vec<u8>> =
        Zeroizing::new(digits[4..].iter().rev().map(|c| c - b'0').collect());
    let len = shifted.len();
    for (i, d) in shifted.iter_mut().enumerate() {
        let by = u8::try_from((len + i + 3) % 10).ok()?;
        *d = (*d + 10 - by) % 10;
    }
    // Reserved up front (more than needed), so the buffer never moves and leaves no copy.
    let mut bytes = Zeroizing::new(Vec::with_capacity(len));
    for t in shifted.chunks(3) {
        let value = u16::from(t[0]) * 100 + u16::from(t[1]) * 10 + u16::from(t[2]);
        bytes.push(u8::try_from(value).ok()?);
    }
    Some(bytes)
}

/// The last four characters of a tax number — all a line or an audit payload shows of it.
pub fn last4(tax_number: &str) -> String {
    let n = tax_number.chars().count();
    tax_number.chars().skip(n.saturating_sub(4)).collect()
}

fn day(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d").to_string()
}

/// What the import is asked to do.
pub struct ImportRequest {
    /// The gateway register the cashiers are registered on (`--fn`).
    pub fiscal_number: String,
    /// WebCheck's folder — the one that holds `DB` (`--webcheck-dir`).
    pub webcheck_dir: PathBuf,
    /// The register's number in WebCheck (`--webcheck-fn`); digits only.
    pub webcheck_fn: String,
    /// Only these cashiers (tax numbers) of that register (`--only-inn`); empty: all of them.
    pub only_inn: Vec<String>,
    /// Read and check, write nothing (`--dry-run`).
    pub dry_run: bool,
}

/// Why nothing was imported. Nothing was written.
#[derive(Debug)]
pub enum ImportRefusal {
    /// `--webcheck-fn` is not a register number.
    RegisterNumber,
    /// `--fn` is not a register of this gateway.
    NotOnGateway { fiscal_number: String },
    /// A production register takes the cashiers of the same register only.
    ProductionOtherRegister {
        fiscal_number: String,
        webcheck_fn: String,
    },
    /// WebCheck has no database of that register in that folder.
    DatabaseNotFound { register: String, folder: PathBuf },
    /// The database has no `OPERATORS` table.
    NoOperatorsTable { register: String },
    /// The database could not be read.
    DatabaseUnreadable { register: String, reason: String },
    /// The gateway's own database.
    Infrastructure(String),
}

impl std::fmt::Display for ImportRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportRefusal::RegisterNumber => write!(
                f,
                "--webcheck-fn must be the register's number in WebCheck, digits only \
                 (nothing was read, nothing was written)"
            ),
            ImportRefusal::NotOnGateway { fiscal_number } => write!(
                f,
                "register {fiscal_number} is not on this gateway — add it with \
                 `prro admin add-fn` first (nothing was read, nothing was written)"
            ),
            ImportRefusal::ProductionOtherRegister {
                fiscal_number,
                webcheck_fn,
            } => write!(
                f,
                "register {fiscal_number} is a production register: its cashiers are imported \
                 only from the same register in WebCheck (--webcheck-fn {fiscal_number}), not \
                 from register {webcheck_fn} — a production register's cashiers are the ones \
                 registered for it at the tax service (nothing was read, nothing was written)"
            ),
            ImportRefusal::DatabaseNotFound { register, folder } => write!(
                f,
                "WebCheck has no database of register {register} in {} (no {register}.db there; \
                 --webcheck-dir is WebCheck's own folder, the one that holds DB) — nothing was \
                 written",
                folder.display()
            ),
            ImportRefusal::NoOperatorsTable { register } => write!(
                f,
                "the WebCheck database of register {register} has no OPERATORS table — it is not \
                 a WebCheck register database (nothing was written)"
            ),
            ImportRefusal::DatabaseUnreadable { register, reason } => write!(
                f,
                "the WebCheck database of register {register} could not be read ({reason}) — \
                 nothing was written"
            ),
            ImportRefusal::Infrastructure(what) => write!(f, "{what} (nothing was written)"),
        }
    }
}

impl ImportRefusal {
    /// BSD sysexits, as the other admin commands.
    pub fn exit_code(&self) -> i32 {
        match self {
            ImportRefusal::DatabaseNotFound { .. } | ImportRefusal::Infrastructure(_) => 66,
            ImportRefusal::NoOperatorsTable { .. } | ImportRefusal::DatabaseUnreadable { .. } => 65,
            ImportRefusal::RegisterNumber
            | ImportRefusal::NotOnGateway { .. }
            | ImportRefusal::ProductionOtherRegister { .. } => 64,
        }
    }
}

/// What became of one cashier of the WebCheck register.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Imported {
        valid_to: Option<DateTime<Utc>>,
    },
    /// Dry run: he would be imported. `certificate_from_ca`: his key carries no certificate,
    /// the import fetches it from the CA and checks it then.
    WouldImport {
        valid_to: Option<DateTime<Utc>>,
        certificate_from_ca: bool,
    },
    /// On the gateway register already, with this key: left as is.
    AlreadyRegistered,
    /// Not imported; the reason in words (no password, no key path, no full tax number).
    Skipped(String),
    /// Not named by `--only-inn`.
    LeftOut,
}

impl Outcome {
    fn tag(&self) -> &'static str {
        match self {
            Outcome::Imported { .. } => "imported",
            Outcome::WouldImport { .. } => "would_import",
            Outcome::AlreadyRegistered => "already_registered",
            Outcome::Skipped(_) => "skipped",
            Outcome::LeftOut => "left_out",
        }
    }
}

/// One cashier of the WebCheck register: his name, the last four digits of his tax number, what
/// became of him.
#[derive(Debug, Clone)]
pub struct CashierLine {
    pub name: String,
    pub inn_last4: String,
    pub outcome: Outcome,
}

/// What [`import_operators`] did.
#[derive(Debug)]
pub struct ImportReport {
    pub fiscal_number: String,
    pub webcheck_fn: String,
    pub dry_run: bool,
    pub cashiers: Vec<CashierLine>,
    /// Last four digits of the cashiers WebCheck holds a deferred key of (never imported).
    pub deferred_keys: Vec<String>,
    /// Last four digits of the `--only-inn` values that name no cashier of the register.
    pub only_inn_not_found: Vec<String>,
    /// The summary audit row could not be written (the cashiers' own rows were).
    pub audit_error: Option<String>,
}

impl ImportReport {
    fn count(&self, tag: &str) -> usize {
        self.cashiers
            .iter()
            .filter(|c| c.outcome.tag() == tag)
            .count()
    }

    /// Is at least one cashier of the request on the gateway register now (imported, or there
    /// already with this key) — or, in a dry run, would be? Otherwise the command fails.
    pub fn anyone_on_gateway(&self) -> bool {
        self.cashiers.iter().any(|c| {
            matches!(
                c.outcome,
                Outcome::Imported { .. } | Outcome::WouldImport { .. } | Outcome::AlreadyRegistered
            )
        })
    }

    /// The lines the command prints.
    pub fn lines(&self) -> Vec<String> {
        let until = |valid_to: &Option<DateTime<Utc>>| {
            valid_to
                .map(|t| format!(", valid until {}", day(t)))
                .unwrap_or_default()
        };
        let mut out = vec![format!(
            "WebCheck register {} -> gateway register {}{}",
            self.webcheck_fn,
            self.fiscal_number,
            if self.dry_run {
                " (dry run: nothing is written)"
            } else {
                ""
            }
        )];
        for c in &self.cashiers {
            let who = format!("{} (…{})", c.name, c.inn_last4);
            out.push(match &c.outcome {
                Outcome::Imported { valid_to } => {
                    format!(
                        "  imported      {who}: key file exists, opens{}",
                        until(valid_to)
                    )
                }
                Outcome::WouldImport {
                    valid_to,
                    certificate_from_ca: false,
                } => format!(
                    "  would import  {who}: key file exists, opens{}",
                    until(valid_to)
                ),
                Outcome::WouldImport {
                    certificate_from_ca: true,
                    ..
                } => format!(
                    "  would import  {who}: key file exists and opens; it carries no \
                     certificate — the import fetches it from the CA and checks it then"
                ),
                Outcome::AlreadyRegistered => {
                    format!("  already       {who}: on the gateway with this key — left as is")
                }
                Outcome::Skipped(why) => format!("  skipped       {who}: {why}"),
                Outcome::LeftOut => format!("  left out      {who}: not named by --only-inn"),
            });
        }
        for l in &self.only_inn_not_found {
            out.push(format!(
                "  not found     (…{l}): --only-inn names no cashier of this WebCheck register"
            ));
        }
        for l in &self.deferred_keys {
            out.push(format!("  deferred key  (…{l}): {DEFERRED_KEY_NOTE}"));
        }
        let verb = if self.dry_run {
            format!("would import {}", self.count("would_import"))
        } else {
            format!("imported {}", self.count("imported"))
        };
        out.push(format!(
            "{verb}, already on the gateway {}, skipped {}, left out {}",
            self.count("already_registered"),
            self.count("skipped"),
            self.count("left_out"),
        ));
        out
    }
}

/// One row of WebCheck's `OPERATORS`. No `Debug`: it holds the stored password.
struct WebCheckRow {
    name: String,
    key_path: String,
    password: Zeroizing<String>,
    inn: String,
}

/// Run [`OPERATORS_QUERY`] on WebCheck's database, opened read-only and immutable.
async fn read_operators(db: &Path, register: &str) -> Result<Vec<WebCheckRow>, ImportRefusal> {
    use sqlx::{ConnectOptions, Connection};
    let unreadable = |e: sqlx::Error| ImportRefusal::DatabaseUnreadable {
        register: register.to_string(),
        reason: e.to_string(),
    };
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db)
        .read_only(true)
        .immutable(true)
        .create_if_missing(false)
        .connect()
        .await
        .map_err(unreadable)?;
    type Raw = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows = sqlx::query_as::<_, Raw>(OPERATORS_QUERY)
        .fetch_all(&mut conn)
        .await;
    let _ = conn.close().await;
    let rows = rows.map_err(|e| match &e {
        sqlx::Error::Database(d) if d.message().contains("no such table") => {
            ImportRefusal::NoOperatorsTable {
                register: register.to_string(),
            }
        }
        _ => unreadable(e),
    })?;
    let text = |v: Option<String>| v.unwrap_or_default().trim().to_string();
    Ok(rows
        .into_iter()
        .map(|(name, key_path, password, inn)| WebCheckRow {
            name: text(name),
            key_path: text(key_path),
            password: Zeroizing::new(password.unwrap_or_default()),
            inn: text(inn),
        })
        .collect())
}

/// Where and how the cashiers are registered.
struct Target<'a> {
    pool_main: &'a SqlitePool,
    pool_secure: &'a SqlitePool,
    provider: &'a dyn CryptoProvider,
    loader: &'a dyn OperatorKeyLoader,
    fiscal_number: &'a str,
    now: DateTime<Utc>,
    dry_run: bool,
    actor: Option<&'a str>,
}

/// Import the cashiers of one WebCheck register onto a gateway register — THE implementation of
/// `prro admin import-webcheck-operators` (module docs). Every refusal comes before anything is
/// read from WebCheck or written; in a dry run nothing is written at all.
pub async fn import_operators(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    provider: &dyn CryptoProvider,
    loader: &dyn OperatorKeyLoader,
    request: &ImportRequest,
    now: DateTime<Utc>,
    actor: Option<&str>,
) -> Result<ImportReport, ImportRefusal> {
    // Digits only: the register number becomes a file name, nothing else may.
    let register = request.webcheck_fn.trim().to_string();
    if register.is_empty() || !register.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ImportRefusal::RegisterNumber);
    }
    let fiscal_number = request.fiscal_number.trim().to_string();
    let config = fiscal_number_config::get(pool_main, &fiscal_number)
        .await
        .map_err(|e| ImportRefusal::Infrastructure(format!("read fiscal_number_config: {e}")))?
        .ok_or_else(|| ImportRefusal::NotOnGateway {
            fiscal_number: fiscal_number.clone(),
        })?;
    if config.fiscal_mode == FiscalMode::Prod && register != fiscal_number {
        return Err(ImportRefusal::ProductionOtherRegister {
            fiscal_number,
            webcheck_fn: register,
        });
    }
    let db = database_path(&request.webcheck_dir, &register);
    if !db.is_file() {
        return Err(ImportRefusal::DatabaseNotFound {
            register,
            folder: request.webcheck_dir.join("DB"),
        });
    }
    let rows = read_operators(&db, &register).await?;

    let only: Vec<String> = request
        .only_inn
        .iter()
        .map(|i| i.trim().to_string())
        .filter(|i| !i.is_empty())
        .collect();
    let named = |inn: &str| only.is_empty() || only.iter().any(|i| i == inn);
    let (deferred, cashiers): (Vec<WebCheckRow>, Vec<WebCheckRow>) =
        rows.into_iter().partition(|r| r.inn.starts_with('R'));

    let mut report = ImportReport {
        fiscal_number: fiscal_number.clone(),
        webcheck_fn: register,
        dry_run: request.dry_run,
        cashiers: Vec::new(),
        deferred_keys: deferred
            .iter()
            .filter_map(|r| r.inn.strip_prefix('R'))
            .filter(|inn| named(inn))
            .map(last4)
            .collect(),
        only_inn_not_found: only
            .iter()
            .filter(|i| !cashiers.iter().any(|r| r.inn == **i))
            .map(|i| last4(i))
            .collect(),
        audit_error: None,
    };
    drop(deferred);

    let target = Target {
        pool_main,
        pool_secure,
        provider,
        loader,
        fiscal_number: &fiscal_number,
        now,
        dry_run: request.dry_run,
        actor,
    };
    for row in cashiers {
        let name = row.name.clone();
        let inn_last4 = last4(&row.inn);
        let outcome = if named(&row.inn) {
            import_one(&target, row).await
        } else {
            Outcome::LeftOut
        };
        report.cashiers.push(CashierLine {
            name,
            inn_last4,
            outcome,
        });
    }

    if !request.dry_run {
        report.audit_error = record(pool_main, &report, actor).await.err();
    }
    Ok(report)
}

/// One cashier: the checks, then the registration (not in a dry run).
async fn import_one(t: &Target<'_>, row: WebCheckRow) -> Outcome {
    let skipped = |why: &str| Outcome::Skipped(why.to_string());
    let WebCheckRow {
        name,
        key_path,
        password: stored,
        inn,
    } = row;
    if inn.is_empty() {
        return skipped(NO_TAX_NUMBER);
    }
    if name.is_empty() {
        return skipped(NO_NAME);
    }
    let password = webcheck_password(&stored);
    drop(stored);
    let Some(password) = password else {
        return skipped(NO_PASSWORD);
    };
    if key_path.is_empty() || !Path::new(&key_path).is_file() {
        return skipped(KEY_FILE_MISSING);
    }

    // A key-only container gets its certificate from the CA first — what `register_operator`
    // does first, done here so that the checks below see the certificate.
    let opened = std::fs::read(&key_path).ok().and_then(|data| {
        let password = std::str::from_utf8(&password).ok()?;
        crate::crypto::key_file::open(Path::new(&key_path), &data, password).ok()
    });
    let without_certificate = opened.as_ref().is_some_and(|o| {
        matches!(
            o.certificate,
            crate::crypto::key_file::CertificateSource::Missing { .. }
        )
    });
    if without_certificate {
        if t.dry_run {
            return Outcome::WouldImport {
                valid_to: None,
                certificate_from_ca: true,
            };
        }
        if crate::admin::fetch_missing_operator_certificate(t.pool_main, t.provider, opened)
            .await
            .is_err()
        {
            return skipped(NO_CERTIFICATE);
        }
    } else {
        drop(opened);
    }

    // The key: opens with the service's loader, valid now. (The file is there — checked above;
    // a loader that cannot read it after all says so as "does not open".)
    let (cert, valid_to) =
        match open_operator_key(t.loader, &inn, &key_path, &password, t.now).await {
            Ok(ctx) => (ctx.session.cert_der().to_vec(), ctx.session.cert_valid_to()),
            Err(KeyRefusal::NotUsable(_)) => return skipped(KEY_DOES_NOT_OPEN),
            Err(KeyRefusal::Expired { valid_to }) => {
                return Outcome::Skipped(format!(
                    "key file exists and opens, but its certificate expired on {}",
                    day(valid_to)
                ))
            }
        };
    // The certificate's holder, where it names one, is this cashier — `register_operator`'s own
    // check, made here too so that a dry run says it and the skip is worded for the import.
    if let Err(another) = crate::cashier_keys::key_holder_is_cashier(&cert, &inn) {
        return Outcome::Skipped(format!(
            "the key's certificate is issued to another person (tax number …{}), not to this \
             cashier",
            another.holder_last4()
        ));
    }
    // On the register already?
    match operators::find_active_operator(t.pool_secure, t.fiscal_number, &inn).await {
        Err(e) => {
            return Outcome::Skipped(format!("the gateway's cashiers could not be read ({e})"))
        }
        Ok(Some(existing)) => {
            return if holds_key(t.loader, &inn, &existing, &cert).await {
                Outcome::AlreadyRegistered
            } else {
                skipped(OTHER_KEY)
            };
        }
        Ok(None) => {}
    }
    if t.dry_run {
        return Outcome::WouldImport {
            valid_to,
            certificate_from_ca: false,
        };
    }
    let input = AddOperatorInput {
        operator_id: inn,
        name,
        key_path,
        fiscal_number: t.fiscal_number.to_string(),
        password,
    };
    match register_operator(
        t.pool_main,
        t.pool_secure,
        t.provider,
        t.loader,
        input,
        t.now,
        t.actor,
    )
    .await
    {
        Ok(key) => Outcome::Imported {
            valid_to: key.valid_to,
        },
        Err(e) => Outcome::Skipped(format!(
            "not registered: {}",
            crate::admin::AdminError::from(e)
        )),
    }
}

/// Does the gateway's row `existing` hold the key whose certificate is `cert`?
async fn holds_key(
    loader: &dyn OperatorKeyLoader,
    inn: &str,
    existing: &operators::OperatorRow,
    cert: &[u8],
) -> bool {
    let Ok(password) = Coding::decode(&existing.key_pass_enc) else {
        return false;
    };
    match loader
        .load(inn, Path::new(&existing.key_path), &password)
        .await
    {
        Ok(ctx) => ctx.session.cert_der() == cert,
        Err(_) => false,
    }
}

/// The summary audit row: the register, the counts, each cashier's outcome by the last four
/// digits of his tax number. No names, no paths, no passwords.
async fn record(
    pool_main: &SqlitePool,
    report: &ImportReport,
    actor: Option<&str>,
) -> Result<(), String> {
    let payload = serde_json::json!({
        "webcheck_fn": report.webcheck_fn,
        "imported": report.count("imported"),
        "already_registered": report.count("already_registered"),
        "skipped": report.count("skipped"),
        "left_out": report.count("left_out"),
        "cashiers": report
            .cashiers
            .iter()
            .map(|c| serde_json::json!({
                "inn_last4": c.inn_last4,
                "outcome": c.outcome.tag(),
                "reason": match &c.outcome {
                    Outcome::Skipped(why) => Some(why.as_str()),
                    _ => None,
                },
            }))
            .collect::<Vec<_>>(),
        "deferred_keys_not_imported": report.deferred_keys,
        "only_inn_not_found": report.only_inn_not_found,
    })
    .to_string();
    audit_log::append(
        pool_main,
        "operator",
        &report.fiscal_number,
        AUDIT_EVENT,
        Severity::Info,
        actor,
        Some(&payload),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// `prro admin import-webcheck-operators`: the service's key loader, the clock, the process's
/// own output. Returns the exit code.
pub async fn run_import_webcheck_operators(config_path: &Path, request: &ImportRequest) -> i32 {
    run_with(
        config_path,
        request,
        &crate::crypto::InProcessProvider::new(),
        &crate::runtime::key_loader::JksOperatorKeyLoader,
        Utc::now(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
    .await
}

/// [`run_import_webcheck_operators`] with what it uses handed in. The databases are opened as
/// `add-operator` opens them ([`crate::admin::open_for_settings`]): alone — the process lock and
/// a migrating open; beside a serving gateway — no migration, same schema version required. The
/// report goes to `out`, refusals and notes to `err`. Exit code 0 when at least one cashier of
/// the request is (or, dry, would be) on the gateway register; 65 when nobody could be imported.
#[allow(clippy::too_many_arguments)]
pub async fn run_with(
    config_path: &Path,
    request: &ImportRequest,
    provider: &dyn CryptoProvider,
    loader: &dyn OperatorKeyLoader,
    now: DateTime<Utc>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let cfg = std::fs::read_to_string(config_path)
        .map_err(|e| format!("read config: {e}"))
        .and_then(|text| {
            crate::config::AppConfig::from_toml(&text).map_err(|e| format!("parse config: {e}"))
        });
    let cfg = match cfg {
        Ok(cfg) => cfg,
        Err(e) => {
            let _ = writeln!(err, "{COMMAND}: {e}");
            return 66;
        }
    };
    let pools = match crate::admin::open_for_settings(&cfg).await {
        Ok(pools) => pools,
        Err(e) => {
            let _ = writeln!(err, "{COMMAND}: {e}");
            return e.exit_code();
        }
    };
    if pools.beside_service {
        let _ = writeln!(
            err,
            "the gateway is running: the cashiers are added beside it, and it picks them up by \
             itself within a few seconds"
        );
    }
    let result = import_operators(
        &pools.main,
        &pools.secure,
        provider,
        loader,
        request,
        now,
        None,
    )
    .await;
    pools.secure.close().await;
    pools.main.close().await;
    match result {
        Err(refusal) => {
            let _ = writeln!(err, "{COMMAND}: {refusal}");
            refusal.exit_code()
        }
        Ok(report) => {
            for line in report.lines() {
                let _ = writeln!(out, "{line}");
            }
            if let Some(e) = &report.audit_error {
                let _ = writeln!(
                    err,
                    "{COMMAND}: the summary audit row {AUDIT_EVENT} could not be written ({e})"
                );
            }
            if report.anyone_on_gateway() {
                0
            } else {
                let _ = writeln!(err, "{COMMAND}: nobody could be imported");
                65
            }
        }
    }
}
