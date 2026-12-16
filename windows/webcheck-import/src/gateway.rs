//! The gateway's generic operator entrance, as a program calls it:
//!
//! ```text
//! prro.exe admin add-operator --config <cfg> --fn <register> --inn <tax number> --name <name>
//!          --key-path <key file> --if-absent --outcome-codes [--dry-run] [--test-register-only]
//! ```
//!
//! with the key password written to the child's STDIN, one line, then closed — never on its
//! command line, never in its environment, never in a file, never logged. The gateway answers
//! with a token line on stdout, `ADD_OPERATOR_OUTCOME <TOKEN> [field=value ...]`, and the
//! outcome's own exit code; its other output (its words for a person, which may name the key's
//! folder) is read and dropped, never relayed.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use zeroize::Zeroizing;

/// The prefix of the gateway's token line.
pub const OUTCOME_LINE_PREFIX: &str = "ADD_OPERATOR_OUTCOME";

/// One cashier to register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// The gateway register (`--fn`).
    pub fiscal_number: String,
    /// The cashier's tax number (`--inn`).
    pub inn: String,
    pub name: String,
    pub key_path: String,
    /// `--dry-run`: the gateway checks, writes nothing.
    pub dry_run: bool,
    /// `--test-register-only`: the gateway refuses unless the register is a TEST register.
    pub test_register_only: bool,
}

/// The gateway's outcome (its token and fields).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Registered {
        valid_to: Option<String>,
    },
    WouldRegister {
        valid_to: Option<String>,
        certificate_from_ca: bool,
    },
    AlreadySameKey,
    /// On the register already; which key he has there was not compared (a dry run whose key
    /// carries no certificate).
    AlreadyRegistered,
    AlreadyOtherKey,
    KeyFileMissing,
    KeyDoesNotOpen,
    CertificateExpired {
        valid_to: Option<String>,
    },
    KeyOfAnotherPerson {
        holder_last4: String,
    },
    NoCertificate,
    RegisterUnknown,
    RegisterNotTest,
    InvalidInput,
    Failed,
}

impl Outcome {
    /// The exit code the gateway gives this outcome (`add-operator --outcome-codes`).
    pub fn exit_code(&self) -> i32 {
        match self {
            Outcome::Registered { .. }
            | Outcome::WouldRegister { .. }
            | Outcome::AlreadySameKey => 0,
            Outcome::InvalidInput => 64,
            Outcome::Failed => 70,
            Outcome::AlreadyRegistered => 80,
            Outcome::AlreadyOtherKey => 81,
            Outcome::KeyFileMissing => 82,
            Outcome::KeyDoesNotOpen => 83,
            Outcome::CertificateExpired { .. } => 84,
            Outcome::KeyOfAnotherPerson { .. } => 85,
            Outcome::NoCertificate => 86,
            Outcome::RegisterUnknown => 87,
            Outcome::RegisterNotTest => 88,
        }
    }
}

/// What the gateway answered for one cashier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub outcome: Outcome,
    /// It ran beside the serving gateway (`service=running`).
    pub service_running: bool,
}

/// The gateway could not be asked, or gave no answer this tool understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayError {
    /// The program did not start.
    NotStarted(String),
    /// It printed no token line (a gateway older than `--outcome-codes` answers its own
    /// argument error, exit 2).
    NoOutcome { exit_code: Option<i32> },
    /// A token this tool does not know, or an exit code that does not belong to the token.
    Unexpected {
        token: String,
        exit_code: Option<i32>,
    },
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = |c: &Option<i32>| c.map_or("none".to_string(), |c| c.to_string());
        match self {
            GatewayError::NotStarted(why) => write!(f, "the gateway program did not start ({why})"),
            GatewayError::NoOutcome { exit_code } => write!(
                f,
                "the gateway answered without an outcome line (exit code {}) — it is older than \
                 `add-operator --outcome-codes`; use the gateway of the same release",
                code(exit_code)
            ),
            GatewayError::Unexpected { token, exit_code } => write!(
                f,
                "the gateway answered {token} with exit code {}, which this tool does not know — \
                 use the gateway of the same release",
                code(exit_code)
            ),
        }
    }
}

/// The gateway's operator entrance.
pub trait Gateway {
    /// Register (or, `dry_run`, check) one cashier; `password` is his key password (no line
    /// break in it).
    fn add_operator(
        &mut self,
        registration: &Registration,
        password: &[u8],
    ) -> Result<Answer, GatewayError>;
}

/// The gateway's answer from its stdout and exit code: the first line that starts with
/// [`OUTCOME_LINE_PREFIX`] (a log the program writes to stdout may come before it).
pub fn parse_answer(stdout: &str, exit_code: Option<i32>) -> Result<Answer, GatewayError> {
    let Some(line) = stdout
        .lines()
        .find(|l| l.starts_with(&format!("{OUTCOME_LINE_PREFIX} ")))
    else {
        return Err(GatewayError::NoOutcome { exit_code });
    };
    let mut words = line.split_whitespace().skip(1);
    let token = words.next().unwrap_or_default().to_string();
    let mut fields = std::collections::BTreeMap::new();
    for word in words {
        if let Some((k, v)) = word.split_once('=') {
            fields.insert(k.to_string(), v.to_string());
        }
    }
    let field = |k: &str| fields.get(k).cloned();
    let outcome = match token.as_str() {
        "REGISTERED" => Outcome::Registered {
            valid_to: field("valid_to"),
        },
        "WOULD_REGISTER" => Outcome::WouldRegister {
            valid_to: field("valid_to"),
            certificate_from_ca: field("certificate").as_deref() == Some("from-ca"),
        },
        "ALREADY_SAME_KEY" => Outcome::AlreadySameKey,
        "ALREADY_REGISTERED" => Outcome::AlreadyRegistered,
        "ALREADY_OTHER_KEY" => Outcome::AlreadyOtherKey,
        "KEY_FILE_MISSING" => Outcome::KeyFileMissing,
        "KEY_DOES_NOT_OPEN" => Outcome::KeyDoesNotOpen,
        "CERTIFICATE_EXPIRED" => Outcome::CertificateExpired {
            valid_to: field("valid_to"),
        },
        "KEY_OF_ANOTHER_PERSON" => Outcome::KeyOfAnotherPerson {
            holder_last4: crate::last4(&field("holder_last4").unwrap_or_default()),
        },
        "NO_CERTIFICATE" => Outcome::NoCertificate,
        "REGISTER_UNKNOWN" => Outcome::RegisterUnknown,
        "REGISTER_NOT_TEST" => Outcome::RegisterNotTest,
        "INVALID_INPUT" => Outcome::InvalidInput,
        "FAILED" => Outcome::Failed,
        _ => return Err(GatewayError::Unexpected { token, exit_code }),
    };
    if exit_code != Some(outcome.exit_code()) {
        return Err(GatewayError::Unexpected { token, exit_code });
    }
    Ok(Answer {
        outcome,
        service_running: field("service").as_deref() == Some("running"),
    })
}

/// The gateway program (`prro.exe`) and its config, run once per cashier.
pub struct ProcessGateway {
    pub program: PathBuf,
    pub config: OsString,
}

impl Gateway for ProcessGateway {
    fn add_operator(&mut self, r: &Registration, password: &[u8]) -> Result<Answer, GatewayError> {
        let mut command = Command::new(&self.program);
        command
            .args(["admin", "add-operator", "--config"])
            .arg(&self.config)
            .args(["--fn", &r.fiscal_number, "--inn", &r.inn, "--name", &r.name])
            .args(["--key-path", &r.key_path, "--if-absent", "--outcome-codes"]);
        if r.dry_run {
            command.arg("--dry-run");
        }
        if r.test_register_only {
            command.arg("--test-register-only");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| GatewayError::NotStarted(e.kind().to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            // Reserved up front, so the buffer never moves and leaves no copy.
            let mut line = Zeroizing::new(Vec::with_capacity(password.len() + 1));
            line.extend_from_slice(password);
            line.push(b'\n');
            // A gateway that refuses before it reads the password closes its end: its answer
            // says why, the write's failure says nothing more.
            let _ = stdin.write_all(&line);
            // Dropped here: the child sees the end of its input.
        }
        let output = child
            .wait_with_output()
            .map_err(|e| GatewayError::NotStarted(e.kind().to_string()))?;
        parse_answer(
            &String::from_utf8_lossy(&output.stdout),
            output.status.code(),
        )
    }
}
