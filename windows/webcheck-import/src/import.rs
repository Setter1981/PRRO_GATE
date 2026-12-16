//! One WebCheck register's cashiers onto one gateway register.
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
//! What only WebCheck's row can tell is checked here: a tax number, a name, a readable password,
//! a key path. Everything about the key — the file is there, opens with the password, is valid
//! now, is issued to this cashier, he is on the register already with it — is the gateway's
//! (`add-operator --if-absent`), and so is the registration itself. A cashier who cannot be
//! imported is skipped with the reason; the rest go on. A production register takes the
//! cashiers of the same register only: for another WebCheck register the gateway is called
//! with `--test-register-only`.
//!
//! ## Secrets
//!
//! The password lives in `Zeroizing` buffers from the row to the child's stdin and nowhere else:
//! never printed, never an argument, never in the environment. A key path is never printed; a
//! tax number only as its last four digits.

use std::io::Write;
use std::path::PathBuf;

use crate::database::{database_path, read_operators, ReadRefusal, WebCheckRow};
use crate::gateway::{Gateway, GatewayError, Outcome, Registration};
use crate::last4;
use crate::password::{webcheck_password, PasswordProblem};

const COMMAND: &str = "prro-webcheck-import";

const NO_TAX_NUMBER: &str = "WebCheck holds no tax number for this cashier";
const NO_NAME: &str = "WebCheck holds no name for this cashier";
const EMPTY_PASSWORD: &str = "WebCheck holds an EMPTY key password for this cashier";
const UNREADABLE_PASSWORD: &str =
    "WebCheck holds the key password for this cashier in a form that could not be read";
const PASSWORD_WITH_LINE_BREAK: &str =
    "WebCheck holds a key password with a line break in it, which cannot be handed to the gateway";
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

/// What the import is asked to do.
#[derive(Debug, Clone)]
pub struct Request {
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

/// Why nothing was imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `--webcheck-fn` is not a register number.
    RegisterNumber,
    /// WebCheck has no database of that register in that folder.
    DatabaseNotFound { register: String, folder: PathBuf },
    /// The database has no `OPERATORS` table.
    NoOperatorsTable { register: String },
    /// The database could not be read.
    DatabaseUnreadable { register: String, reason: String },
    /// `--fn` is not a register of this gateway (the gateway's `REGISTER_UNKNOWN`).
    NotOnGateway { fiscal_number: String },
    /// A production register takes the cashiers of the same register only (the gateway's
    /// `REGISTER_NOT_TEST`).
    ProductionOtherRegister {
        fiscal_number: String,
        webcheck_fn: String,
    },
    /// The gateway could not be asked.
    Gateway(GatewayError),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::RegisterNumber => write!(
                f,
                "--webcheck-fn must be the register's number in WebCheck, digits only \
                 (nothing was read, nothing was written)"
            ),
            Refusal::DatabaseNotFound { register, folder } => write!(
                f,
                "WebCheck has no database of register {register} in {} (no {register}.db there; \
                 --webcheck-dir is WebCheck's own folder, the one that holds DB) — nothing was \
                 written. A register in TEST mode in WebCheck keeps its working data in \
                 {register}_TS.db, which this tool does not read",
                folder.display()
            ),
            Refusal::NoOperatorsTable { register } => write!(
                f,
                "the WebCheck database of register {register} has no OPERATORS table — it is not \
                 a WebCheck register database (nothing was written)"
            ),
            Refusal::DatabaseUnreadable { register, reason } => write!(
                f,
                "the WebCheck database of register {register} could not be read ({reason}) — \
                 nothing was written"
            ),
            Refusal::NotOnGateway { fiscal_number } => write!(
                f,
                "register {fiscal_number} is not on this gateway — add it with \
                 `prro admin add-fn` first (nothing was written)"
            ),
            Refusal::ProductionOtherRegister {
                fiscal_number,
                webcheck_fn,
            } => write!(
                f,
                "register {fiscal_number} is a production register: its cashiers are imported \
                 only from the same register in WebCheck (--webcheck-fn {fiscal_number}), not \
                 from register {webcheck_fn} — a production register's cashiers are the ones \
                 registered for it at the tax service (nothing was written)"
            ),
            Refusal::Gateway(e) => write!(f, "{e}"),
        }
    }
}

impl Refusal {
    /// BSD sysexits, as the gateway's own commands.
    pub fn exit_code(&self) -> i32 {
        match self {
            Refusal::DatabaseNotFound { .. } => 66,
            Refusal::NoOperatorsTable { .. } | Refusal::DatabaseUnreadable { .. } => 65,
            Refusal::RegisterNumber
            | Refusal::NotOnGateway { .. }
            | Refusal::ProductionOtherRegister { .. } => 64,
            Refusal::Gateway(_) => 69,
        }
    }
}

/// What became of one cashier of the WebCheck register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CashierOutcome {
    Imported {
        valid_to: Option<String>,
    },
    /// Dry run: he would be imported. `certificate_from_ca`: his key carries no certificate,
    /// the real run fetches it from the CA and checks it then.
    WouldImport {
        valid_to: Option<String>,
        certificate_from_ca: bool,
    },
    /// On the gateway register already, with this key: left as is.
    AlreadyRegistered,
    /// Dry run: on the gateway register already; whether with this key is known only when the
    /// key's certificate is fetched (the real run).
    AlreadyKeyNotCompared,
    /// Not imported; the reason in words (no password, no key path, no full tax number).
    Skipped(String),
    /// Not named by `--only-inn`.
    LeftOut,
}

impl CashierOutcome {
    fn tag(&self) -> &'static str {
        match self {
            CashierOutcome::Imported { .. } => "imported",
            CashierOutcome::WouldImport { .. } => "would_import",
            CashierOutcome::AlreadyRegistered | CashierOutcome::AlreadyKeyNotCompared => {
                "already_registered"
            }
            CashierOutcome::Skipped(_) => "skipped",
            CashierOutcome::LeftOut => "left_out",
        }
    }
}

/// One cashier of the WebCheck register: his name, the last four digits of his tax number, what
/// became of him.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashierLine {
    pub name: String,
    pub inn_last4: String,
    pub outcome: CashierOutcome,
}

/// What [`import`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub fiscal_number: String,
    pub webcheck_fn: String,
    pub dry_run: bool,
    pub cashiers: Vec<CashierLine>,
    /// Last four digits of the cashiers WebCheck holds a deferred key of (never imported).
    pub deferred_keys: Vec<String>,
    /// Last four digits of the `--only-inn` values that name no cashier of the register.
    pub only_inn_not_found: Vec<String>,
    /// A cashier's stored password was empty (the test-mode database hint is printed once).
    pub empty_password_seen: bool,
    /// The gateway said it ran beside the serving gateway.
    pub service_running: bool,
}

impl Report {
    fn count(&self, tag: &str) -> usize {
        self.cashiers
            .iter()
            .filter(|c| c.outcome.tag() == tag)
            .count()
    }

    /// Is at least one cashier of the request on the gateway register now (imported, or there
    /// already) — or, in a dry run, would be? Otherwise the command fails.
    pub fn anyone_on_gateway(&self) -> bool {
        self.cashiers.iter().any(|c| {
            matches!(
                c.outcome,
                CashierOutcome::Imported { .. }
                    | CashierOutcome::WouldImport { .. }
                    | CashierOutcome::AlreadyRegistered
                    | CashierOutcome::AlreadyKeyNotCompared
            )
        })
    }

    /// The lines the command prints.
    pub fn lines(&self) -> Vec<String> {
        let until = |valid_to: &Option<String>| {
            valid_to
                .as_ref()
                .map(|d| format!(", valid until {d}"))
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
                CashierOutcome::Imported { valid_to } => {
                    format!(
                        "  imported      {who}: key file exists, opens{}",
                        until(valid_to)
                    )
                }
                CashierOutcome::WouldImport {
                    valid_to,
                    certificate_from_ca: false,
                } => format!(
                    "  would import  {who}: key file exists, opens{}",
                    until(valid_to)
                ),
                CashierOutcome::WouldImport {
                    certificate_from_ca: true,
                    ..
                } => format!(
                    "  would import  {who}: key file exists and opens; it carries no \
                     certificate — the import fetches it from the CA and checks it then"
                ),
                CashierOutcome::AlreadyRegistered => {
                    format!("  already       {who}: on the gateway with this key — left as is")
                }
                CashierOutcome::AlreadyKeyNotCompared => format!(
                    "  already       {who}: on the gateway already; his key file carries no \
                     certificate, so whether it is the key he has there is checked by the real \
                     run"
                ),
                CashierOutcome::Skipped(why) => format!("  skipped       {who}: {why}"),
                CashierOutcome::LeftOut => {
                    format!("  left out      {who}: not named by --only-inn")
                }
            });
        }
        if self.empty_password_seen {
            out.push(format!(
                "  note          an EMPTY password in DB\\{wc}.db: a register in TEST mode in \
                 WebCheck keeps its working data in DB\\{wc}_TS.db, not in DB\\{wc}.db — this \
                 tool reads only DB\\{wc}.db",
                wc = self.webcheck_fn
            ));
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

/// The import stopped (nothing more was asked of the gateway). `partial`: what was done before
/// the stop — the gateway refuses a register or cannot be asked at its first call, so in
/// practice nobody was registered yet.
#[derive(Debug)]
pub struct Stopped {
    pub refusal: Refusal,
    pub partial: Option<Box<Report>>,
}

impl From<Refusal> for Stopped {
    fn from(refusal: Refusal) -> Self {
        Stopped {
            refusal,
            partial: None,
        }
    }
}

/// Import the cashiers of one WebCheck register onto a gateway register (module docs). The
/// refusals of the request itself and of WebCheck's database come before the gateway is
/// called; in a dry run the gateway writes nothing.
pub fn import(request: &Request, gateway: &mut dyn Gateway) -> Result<Report, Stopped> {
    // Digits only: the register number becomes a file name, nothing else may.
    let register = request.webcheck_fn.trim().to_string();
    if register.is_empty() || !register.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Refusal::RegisterNumber.into());
    }
    let fiscal_number = request.fiscal_number.trim().to_string();
    let db = database_path(&request.webcheck_dir, &register);
    if !db.is_file() {
        return Err(Refusal::DatabaseNotFound {
            register,
            folder: request.webcheck_dir.join("DB"),
        }
        .into());
    }
    let rows = read_operators(&db).map_err(|e| match e {
        ReadRefusal::NoOperatorsTable => Refusal::NoOperatorsTable {
            register: register.clone(),
        },
        ReadRefusal::Unreadable(reason) => Refusal::DatabaseUnreadable {
            register: register.clone(),
            reason,
        },
    })?;

    let only: Vec<String> = request
        .only_inn
        .iter()
        .map(|i| i.trim().to_string())
        .filter(|i| !i.is_empty())
        .collect();
    let named = |inn: &str| only.is_empty() || only.iter().any(|i| i == inn);
    let (deferred, cashiers): (Vec<WebCheckRow>, Vec<WebCheckRow>) =
        rows.into_iter().partition(|r| r.inn.starts_with('R'));

    let mut report = Report {
        fiscal_number: fiscal_number.clone(),
        webcheck_fn: register.clone(),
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
        empty_password_seen: false,
        service_running: false,
    };
    drop(deferred);

    // A production register's cashiers come from the same register only: for another one the
    // gateway refuses a production register.
    let test_register_only = register != fiscal_number;
    for row in cashiers {
        let name = row.name.clone();
        let inn_last4 = last4(&row.inn);
        let outcome = if !named(&row.inn) {
            CashierOutcome::LeftOut
        } else {
            match import_one(
                gateway,
                row,
                &fiscal_number,
                request.dry_run,
                test_register_only,
                &mut report,
            ) {
                Ok(outcome) => outcome,
                Err(refusal) => {
                    let registered = report
                        .cashiers
                        .iter()
                        .any(|c| matches!(c.outcome, CashierOutcome::Imported { .. }));
                    return Err(Stopped {
                        refusal,
                        partial: registered.then(|| Box::new(report)),
                    });
                }
            }
        };
        report.cashiers.push(CashierLine {
            name,
            inn_last4,
            outcome,
        });
    }
    Ok(report)
}

/// One cashier: what WebCheck's row must hold, then the gateway. `Err`: stop the import.
fn import_one(
    gateway: &mut dyn Gateway,
    row: WebCheckRow,
    fiscal_number: &str,
    dry_run: bool,
    test_register_only: bool,
    report: &mut Report,
) -> Result<CashierOutcome, Refusal> {
    let skipped = |why: &str| Ok(CashierOutcome::Skipped(why.to_string()));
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
    let password = match password {
        Ok(password) => password,
        Err(PasswordProblem::Empty) => {
            report.empty_password_seen = true;
            return skipped(EMPTY_PASSWORD);
        }
        Err(PasswordProblem::Unreadable) => return skipped(UNREADABLE_PASSWORD),
    };
    if password.iter().any(|b| *b == b'\n' || *b == b'\r') {
        return skipped(PASSWORD_WITH_LINE_BREAK);
    }
    if key_path.is_empty() {
        return skipped(KEY_FILE_MISSING);
    }
    let registration = Registration {
        fiscal_number: fiscal_number.to_string(),
        inn,
        name,
        key_path,
        dry_run,
        test_register_only,
    };
    let answer = gateway
        .add_operator(&registration, &password)
        .map_err(Refusal::Gateway)?;
    drop(password);
    report.service_running |= answer.service_running;
    Ok(match answer.outcome {
        Outcome::Registered { valid_to } => CashierOutcome::Imported { valid_to },
        Outcome::WouldRegister {
            valid_to,
            certificate_from_ca,
        } => CashierOutcome::WouldImport {
            valid_to,
            certificate_from_ca,
        },
        Outcome::AlreadySameKey => CashierOutcome::AlreadyRegistered,
        Outcome::AlreadyRegistered => CashierOutcome::AlreadyKeyNotCompared,
        Outcome::AlreadyOtherKey => CashierOutcome::Skipped(OTHER_KEY.to_string()),
        Outcome::KeyFileMissing => CashierOutcome::Skipped(KEY_FILE_MISSING.to_string()),
        Outcome::KeyDoesNotOpen => CashierOutcome::Skipped(KEY_DOES_NOT_OPEN.to_string()),
        Outcome::CertificateExpired { valid_to } => CashierOutcome::Skipped(match valid_to {
            Some(d) => format!("key file exists and opens, but its certificate expired on {d}"),
            None => "key file exists and opens, but its certificate has expired".to_string(),
        }),
        Outcome::KeyOfAnotherPerson { holder_last4 } => CashierOutcome::Skipped(format!(
            "the key's certificate is issued to another person (tax number …{holder_last4}), not \
             to this cashier"
        )),
        Outcome::NoCertificate => CashierOutcome::Skipped(NO_CERTIFICATE.to_string()),
        Outcome::InvalidInput => CashierOutcome::Skipped(
            "not registered: the gateway refused what WebCheck holds for him as input \
             (INVALID_INPUT)"
                .to_string(),
        ),
        Outcome::Failed => CashierOutcome::Skipped(
            "not registered: the gateway could not register him (FAILED) — run its \
             add-operator for him by hand to see why"
                .to_string(),
        ),
        Outcome::RegisterUnknown => {
            return Err(Refusal::NotOnGateway {
                fiscal_number: fiscal_number.to_string(),
            })
        }
        Outcome::RegisterNotTest => {
            return Err(Refusal::ProductionOtherRegister {
                fiscal_number: fiscal_number.to_string(),
                webcheck_fn: report.webcheck_fn.clone(),
            })
        }
    })
}

/// The whole command: the report to `out`, refusals and notes to `err`. Exit code 0 when at
/// least one cashier of the request is (or, dry, would be) on the gateway register; 65 when
/// nobody could be imported; a refusal's own code otherwise.
pub fn run(
    request: &Request,
    gateway: &mut dyn Gateway,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match import(request, gateway) {
        Err(Stopped { refusal, partial }) => {
            if let Some(report) = partial {
                for line in report.lines() {
                    let _ = writeln!(out, "{line}");
                }
            }
            let _ = writeln!(err, "{COMMAND}: {refusal}");
            refusal.exit_code()
        }
        Ok(report) => {
            if report.service_running {
                let _ = writeln!(
                    err,
                    "the gateway is running: the cashiers are added beside it, and it picks \
                     them up by itself within a few seconds"
                );
            }
            for line in report.lines() {
                let _ = writeln!(out, "{line}");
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
