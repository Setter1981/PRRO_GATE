//! The tax service's **command API** (`/fs/cmd`) — read-only questions about a register.
//!
//! Besides the fiscal gRPC service, the tax service answers JSON commands POSTed to
//! `/fs/cmd`: which registers a key may work with (`Objects`), the cashiers (`Operators`),
//! the register's state (`TransactionsRegistrarState`), what it holds under a local number
//! (`DocumentInfoByLocalNum`), a shift's documents (`Documents`), a document itself (`Check`),
//! the shifts of a period (`Shifts`), the last shift's totals (`LastShiftTotals`) and its clock
//! (`ServerState`). Every one of them only reads; none changes anything at the tax service or
//! in this gateway.
//!
//! The body is the command's JSON, signed by the register's cashier key as an ATTACHED CAdES
//! signature — the same signature the fiscal calls carry (`build_fn_sign`); `Check` and
//! `ServerState` go unsigned.
//!
//! The answer: 200 with JSON — the answer; 204 with nothing — not found; 404 with text — the
//! register is not registered; anything else — an error. See [`CmdOutcome`].
//!
//! **Demo mode.** The tax service's demo server (`cabinet.tax.gov.ua:9443`) speaks gRPC only —
//! it has no command API — and the production command API knows nothing of demo documents. So
//! a register in test mode is never asked about at the production address: every command for
//! it answers [`CmdOutcome::NotSupportedInDemo`] without a byte sent. The rule is
//! [`command_api_access`], decided from the register's configuration.
//!
//! ADR-M2-6: nothing here takes a database handle.

pub mod answers;
pub mod http;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::crypto::session::SigningSession;
use crate::db::models::enums::FiscalMode;
use crate::runtime::environment_guard::{endpoint_kind, EndpointKind};

pub use answers::{
    DocumentEntry, DocumentInfo, DocumentsAnswer, LastShiftTotals, ObjectsAnswer, OperatorEntry,
    OperatorsAnswer, RegistrarState, ServerState, ShiftEntry, ShiftsAnswer, TaxObject,
    TransactionsRegistrar,
};
pub use http::{
    CommandClientSettings, HttpDpsCommandClient, UnsignedCommandClient, DEFAULT_COMMAND_URL,
};

/// What a register in demo mode is told instead of an answer.
pub const NOT_SUPPORTED_IN_DEMO: &str =
    "у демо-режимі не підтримується: демо-сервер ДПС не надає командного API";

// ── the rule ─────────────────────────────────────────────────────────────────────────────────

/// Whether a register may be asked about at the tax service's command API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandApiAccess {
    /// A production register: its questions go to the production command API.
    Production,
    /// A register in demo mode: nothing is sent; every command answers
    /// [`CmdOutcome::NotSupportedInDemo`].
    Demo,
}

/// THE demo rule — decided from the register's configuration alone:
///
/// * a register in test mode (`fiscal_number_config.fiscal_mode = 'test'`) → [`Demo`];
/// * a register whose fiscal address (`dps_endpoint`, the one the service gives it) is a test
///   one — the demo server `cabinet.tax.gov.ua:9443` or a local simulator
///   ([`endpoint_kind`]) → [`Demo`];
/// * otherwise → [`Production`].
///
/// An address that cannot be read is no evidence either way; the mode then decides.
///
/// A question about a KEY rather than a register (`doctor --registers`: which registers may this
/// key work with) has no register mode to read: the directory is the production one, and the
/// caller says so by passing [`CommandApiAccess::Production`] itself.
///
/// [`Demo`]: CommandApiAccess::Demo
/// [`Production`]: CommandApiAccess::Production
pub fn command_api_access(fiscal_mode: FiscalMode, dps_endpoint: Option<&str>) -> CommandApiAccess {
    let test_address = dps_endpoint
        .is_some_and(|endpoint| matches!(endpoint_kind(endpoint), Ok(EndpointKind::Test)));
    if fiscal_mode == FiscalMode::Test || test_address {
        CommandApiAccess::Demo
    } else {
        CommandApiAccess::Production
    }
}

// ── the commands ─────────────────────────────────────────────────────────────────────────────

/// One command. A register is named by its fiscal number (`NumFiscal`, a JSON number); a
/// DOCUMENT's fiscal number (`Check.NumFiscal`) and a shift id (`Documents.ShiftId`) are text,
/// as the tax service's own client sends them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DpsCommand {
    Objects,
    Operators,
    TransactionsRegistrarState {
        num_fiscal: u64,
        offline_session_id: Option<i64>,
        offline_seed: Option<i64>,
    },
    DocumentInfoByLocalNum {
        num_fiscal: u64,
        num_local: i64,
    },
    Documents {
        num_fiscal: u64,
        shift_id: Option<String>,
        open_shift_fiscal_num: Option<String>,
    },
    Check {
        registrar_num_fiscal: u64,
        num_fiscal: String,
        original: bool,
    },
    /// `from` / `to` as the tax service reads them, e.g. `2026-12-01T00:00:00.000+02:00`.
    Shifts {
        num_fiscal: u64,
        from: String,
        to: String,
    },
    LastShiftTotals {
        num_fiscal: u64,
    },
    ServerState,
}

impl DpsCommand {
    /// The command's name, as the `Command` field carries it.
    pub fn name(&self) -> &'static str {
        match self {
            DpsCommand::Objects => "Objects",
            DpsCommand::Operators => "Operators",
            DpsCommand::TransactionsRegistrarState { .. } => "TransactionsRegistrarState",
            DpsCommand::DocumentInfoByLocalNum { .. } => "DocumentInfoByLocalNum",
            DpsCommand::Documents { .. } => "Documents",
            DpsCommand::Check { .. } => "Check",
            DpsCommand::Shifts { .. } => "Shifts",
            DpsCommand::LastShiftTotals { .. } => "LastShiftTotals",
            DpsCommand::ServerState => "ServerState",
        }
    }

    /// Whether the body goes signed. The tax service's own client sends `Check` and
    /// `ServerState` unsigned; every other command is signed by the cashier's key.
    pub fn is_signed(&self) -> bool {
        !matches!(self, DpsCommand::Check { .. } | DpsCommand::ServerState)
    }

    /// The command's JSON. Absent optional fields are left out.
    pub fn to_json(&self) -> String {
        let mut body = serde_json::Map::new();
        body.insert("Command".into(), json!(self.name()));
        let mut put = |key: &str, value: Value| {
            body.insert(key.into(), value);
        };
        match self {
            DpsCommand::Objects | DpsCommand::Operators | DpsCommand::ServerState => {}
            DpsCommand::TransactionsRegistrarState {
                num_fiscal,
                offline_session_id,
                offline_seed,
            } => {
                put("NumFiscal", json!(num_fiscal));
                if let Some(id) = offline_session_id {
                    put("OfflineSessionId", json!(id));
                }
                if let Some(seed) = offline_seed {
                    put("OfflineSeed", json!(seed));
                }
            }
            DpsCommand::DocumentInfoByLocalNum {
                num_fiscal,
                num_local,
            } => {
                put("NumFiscal", json!(num_fiscal));
                put("NumLocal", json!(num_local));
            }
            DpsCommand::Documents {
                num_fiscal,
                shift_id,
                open_shift_fiscal_num,
            } => {
                put("NumFiscal", json!(num_fiscal));
                if let Some(id) = shift_id {
                    put("ShiftId", json!(id));
                }
                if let Some(num) = open_shift_fiscal_num {
                    put("OpenShiftFiscalNum", json!(num));
                }
            }
            DpsCommand::Check {
                registrar_num_fiscal,
                num_fiscal,
                original,
            } => {
                put("RegistrarNumFiscal", json!(registrar_num_fiscal));
                put("NumFiscal", json!(num_fiscal));
                put("Original", json!(original));
            }
            DpsCommand::Shifts {
                num_fiscal,
                from,
                to,
            } => {
                put("NumFiscal", json!(num_fiscal));
                put("From", json!(from));
                put("To", json!(to));
            }
            DpsCommand::LastShiftTotals { num_fiscal } => {
                put("NumFiscal", json!(num_fiscal));
            }
        }
        Value::Object(body).to_string()
    }
}

// ── the outcome ──────────────────────────────────────────────────────────────────────────────

/// What came of one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CmdOutcome<T> {
    /// 200 — the answer.
    Ok(T),
    /// 204 — the tax service holds nothing of the kind (e.g. no document under that local
    /// number).
    NotFound,
    /// 404 — the register is not registered (the tax service's text, as sent).
    NotRegistered(String),
    /// The register is in demo mode: nothing was sent ([`NOT_SUPPORTED_IN_DEMO`]).
    NotSupportedInDemo,
    /// Any other status, with the text that came with it.
    Http { status: u16, text: String },
    /// The question could not be put or its answer not read: signing, connection, timeout.
    Transport(String),
    /// An answer came, but not one this command can be read from (not JSON, a different
    /// shape, larger than the cap).
    Decode(String),
}

impl<T> CmdOutcome<T> {
    /// The answer turned into another, every other outcome kept.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> CmdOutcome<U> {
        self.and_then(|answer| CmdOutcome::Ok(f(answer)))
    }

    /// The answer turned into another outcome, every other outcome kept.
    pub fn and_then<U>(self, f: impl FnOnce(T) -> CmdOutcome<U>) -> CmdOutcome<U> {
        match self {
            CmdOutcome::Ok(answer) => f(answer),
            CmdOutcome::NotFound => CmdOutcome::NotFound,
            CmdOutcome::NotRegistered(text) => CmdOutcome::NotRegistered(text),
            CmdOutcome::NotSupportedInDemo => CmdOutcome::NotSupportedInDemo,
            CmdOutcome::Http { status, text } => CmdOutcome::Http { status, text },
            CmdOutcome::Transport(text) => CmdOutcome::Transport(text),
            CmdOutcome::Decode(text) => CmdOutcome::Decode(text),
        }
    }

    /// Whether the tax service answered the question (an answer, "not found", "not
    /// registered") or, for a demo register, nothing was to be asked — as opposed to a failure.
    pub fn is_answer(&self) -> bool {
        matches!(
            self,
            CmdOutcome::Ok(_)
                | CmdOutcome::NotFound
                | CmdOutcome::NotRegistered(_)
                | CmdOutcome::NotSupportedInDemo
        )
    }

    /// One line for an operator for everything but an answer; `None` for `Ok`.
    pub fn describe(&self) -> Option<String> {
        match self {
            CmdOutcome::Ok(_) => None,
            CmdOutcome::NotFound => Some("not found (the tax service answered 204)".into()),
            CmdOutcome::NotRegistered(text) => Some(format!("not registered: {text}")),
            CmdOutcome::NotSupportedInDemo => Some(NOT_SUPPORTED_IN_DEMO.into()),
            CmdOutcome::Http { status, text } => Some(format!("HTTP {status}: {text}")),
            CmdOutcome::Transport(text) => Some(format!("not asked: {text}")),
            CmdOutcome::Decode(text) => Some(format!("the answer could not be read: {text}")),
        }
    }
}

impl<T: Serialize> CmdOutcome<T> {
    /// The outcome as JSON: `{"outcome": "...", ...}` — `answer` for `ok`, `text` for the
    /// rest, `status` for `http_error`.
    pub fn to_json(&self) -> Value {
        match self {
            CmdOutcome::Ok(answer) => json!({
                "outcome": "ok",
                "answer": serde_json::to_value(answer).unwrap_or(Value::Null),
            }),
            CmdOutcome::NotFound => json!({ "outcome": "not_found" }),
            CmdOutcome::NotRegistered(text) => json!({ "outcome": "not_registered", "text": text }),
            CmdOutcome::NotSupportedInDemo => {
                json!({ "outcome": "not_supported_in_demo", "text": NOT_SUPPORTED_IN_DEMO })
            }
            CmdOutcome::Http { status, text } => {
                json!({ "outcome": "http_error", "status": status, "text": text })
            }
            CmdOutcome::Transport(text) => json!({ "outcome": "transport_error", "text": text }),
            CmdOutcome::Decode(text) => json!({ "outcome": "decode_error", "text": text }),
        }
    }
}

/// Read a 200 answer as `T`. A byte-order mark and surrounding whitespace are allowed.
pub fn decode<T: DeserializeOwned>(raw: CmdOutcome<Vec<u8>>) -> CmdOutcome<T> {
    raw.and_then(|bytes| {
        let text = String::from_utf8_lossy(&bytes);
        let trimmed = text.trim().trim_start_matches('\u{feff}').trim();
        match serde_json::from_str(trimmed) {
            Ok(answer) => CmdOutcome::Ok(answer),
            Err(e) => {
                let shown: String = trimmed.chars().take(500).collect();
                CmdOutcome::Decode(format!("{e}; the answer: {shown}"))
            }
        }
    })
}

// ── the client ───────────────────────────────────────────────────────────────────────────────

/// The command API, as K2 / the admin page / the CLI use it. Every typed question is
/// [`send`](Self::send) of its [`DpsCommand`] and a [`decode`] of the answer, so a fake for a
/// test may implement `send` alone, or any question directly.
#[async_trait]
pub trait DpsCommandClient: Send + Sync {
    /// Put one command; the answer's bytes on 200.
    async fn send(&self, command: &DpsCommand) -> CmdOutcome<Vec<u8>>;

    async fn objects(&self) -> CmdOutcome<ObjectsAnswer> {
        decode(self.send(&DpsCommand::Objects).await)
    }

    async fn operators(&self) -> CmdOutcome<OperatorsAnswer> {
        decode(self.send(&DpsCommand::Operators).await)
    }

    async fn registrar_state(
        &self,
        num_fiscal: u64,
        offline_session_id: Option<i64>,
        offline_seed: Option<i64>,
    ) -> CmdOutcome<RegistrarState> {
        decode(
            self.send(&DpsCommand::TransactionsRegistrarState {
                num_fiscal,
                offline_session_id,
                offline_seed,
            })
            .await,
        )
    }

    async fn document_info_by_local_num(
        &self,
        num_fiscal: u64,
        num_local: i64,
    ) -> CmdOutcome<DocumentInfo> {
        decode(
            self.send(&DpsCommand::DocumentInfoByLocalNum {
                num_fiscal,
                num_local,
            })
            .await,
        )
    }

    async fn documents(
        &self,
        num_fiscal: u64,
        shift_id: Option<String>,
        open_shift_fiscal_num: Option<String>,
    ) -> CmdOutcome<DocumentsAnswer> {
        decode(
            self.send(&DpsCommand::Documents {
                num_fiscal,
                shift_id,
                open_shift_fiscal_num,
            })
            .await,
        )
    }

    /// The document itself, as the tax service returns it (bytes, not read here).
    async fn check(
        &self,
        registrar_num_fiscal: u64,
        num_fiscal: String,
        original: bool,
    ) -> CmdOutcome<Vec<u8>> {
        self.send(&DpsCommand::Check {
            registrar_num_fiscal,
            num_fiscal,
            original,
        })
        .await
    }

    async fn shifts(&self, num_fiscal: u64, from: String, to: String) -> CmdOutcome<ShiftsAnswer> {
        decode(
            self.send(&DpsCommand::Shifts {
                num_fiscal,
                from,
                to,
            })
            .await,
        )
    }

    async fn last_shift_totals(&self, num_fiscal: u64) -> CmdOutcome<LastShiftTotals> {
        decode(self.send(&DpsCommand::LastShiftTotals { num_fiscal }).await)
    }

    async fn server_state(&self) -> CmdOutcome<ServerState> {
        decode(self.send(&DpsCommand::ServerState).await)
    }
}

/// The client of a register in demo mode: it sends nothing, and needs no key.
#[derive(Debug, Clone, Copy, Default)]
pub struct DemoCommandClient;

#[async_trait]
impl DpsCommandClient for DemoCommandClient {
    async fn send(&self, _command: &DpsCommand) -> CmdOutcome<Vec<u8>> {
        CmdOutcome::NotSupportedInDemo
    }
}

/// The client for a register: [`DemoCommandClient`] when `access` is [`CommandApiAccess::Demo`]
/// (the key is not even loaded), else an [`HttpDpsCommandClient`] signing with the key
/// `load_signer` gives.
pub async fn client_for<E, F>(
    settings: CommandClientSettings,
    access: CommandApiAccess,
    load_signer: impl FnOnce() -> F,
) -> Result<Box<dyn DpsCommandClient>, E>
where
    F: std::future::Future<Output = Result<SigningSession, E>>,
{
    Ok(match access {
        CommandApiAccess::Demo => Box::new(DemoCommandClient),
        CommandApiAccess::Production => Box::new(HttpDpsCommandClient::new(
            settings,
            access,
            load_signer().await?,
        )),
    })
}
