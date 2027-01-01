//! The licence check: what the gateway asks and what the server answers.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::licence::SignedLicence;

/// `POST`, JSON both ways.
pub const CHECK_PATH: &str = "/license/v1/check";
/// The schema of the request and of the answer.
pub const CHECK_SCHEMA: u32 = 1;
/// The most registers one request may name.
pub const MAX_REGISTERS: usize = 64;
/// The largest request body.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
pub const FISCAL_NUMBER_DIGITS: usize = 10;

/// A register's fiscal number: exactly ten ASCII digits.
pub fn is_fiscal_number(s: &str) -> bool {
    s.len() == FISCAL_NUMBER_DIGITS && s.bytes().all(|b| b.is_ascii_digit())
}

// ------------------------------------------------------------- the request: strict

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRequest {
    pub schema: u32,
    /// 1 to 64 of `A-Z a-z 0-9 - _`.
    pub install_id: String,
    pub gateway_version: String,
    /// 1 to [`MAX_REGISTERS`], each fiscal number once.
    pub registers: Vec<CheckRegister>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRegister {
    pub fiscal_number: String,
    pub tax_number: String,
    /// `false` — a register of the tax service's test server: always full and free.
    pub production: bool,
    /// The EDRPOU of the dealer the client named in the gateway. Absent — nothing is said, and
    /// nothing changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dealer_named: Option<String>,
}

// ------------------------------------------------------------- the answer: open

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckAnswer {
    pub schema: u32,
    /// The server's clock: a PC's clock may be wrong.
    #[serde(with = "crate::utc")]
    pub server_time: DateTime<Utc>,
    /// One for every register asked, in the request's order.
    pub registers: Vec<RegisterAnswer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterAnswer {
    pub fiscal_number: String,
    pub state: RegisterState,
    /// The newest licence. It may be absent while the state is `licensed` or `trial` (the server
    /// cannot issue just now): the one the gateway holds then goes on by its own dates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<SignedLicence>,
    /// The last paid day, in the server's time zone (Kyiv); the licence adds the days of grace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_until: Option<NaiveDate>,
    #[serde(
        default,
        with = "crate::utc::opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub trial_until: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dealer: Option<DealerAnswer>,
    /// Words for the client (Ukrainian). To show, never to parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegisterState {
    /// A term is paid or given (the days of grace included).
    Licensed,
    Trial,
    /// No term, and the trial is over (or cannot begin yet: see the notice).
    None,
    /// A test register needs no licence.
    NotNeeded,
    /// A state a newer server knows.
    #[serde(other)]
    Unknown,
}

/// The dealer `state` is about: for `requested`, `refused` and `change_requested` the one the
/// client named; for `confirmed` the register's own. (While a change waits or after it was
/// refused, the licence goes on naming the confirmed dealer.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DealerAnswer {
    pub edrpou: String,
    pub state: AttachmentState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentState {
    Requested,
    Confirmed,
    Refused,
    /// Another dealer was named over a confirmed one: nothing changes until it is approved.
    ChangeRequested,
    /// A state a newer server knows.
    #[serde(other)]
    Unknown,
}

/// A request that was not answered as a whole (HTTP 400, 413, 429, 503). It says nothing about
/// any register: the gateway goes on with the licence it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorAnswer {
    pub schema: u32,
    /// One of [`reason`].
    pub reason_code: String,
    /// English, for a log.
    pub reason_text: String,
}

/// The codes of [`ErrorAnswer::reason_code`]; new ones may be added.
pub mod reason {
    /// 400: not the JSON of this contract, or a value outside its limits.
    pub const BAD_REQUEST: &str = "bad_request";
    /// 400: `schema` is not [`crate::CHECK_SCHEMA`].
    pub const BAD_SCHEMA: &str = "bad_schema";
    /// 413: the body is over [`crate::MAX_BODY_BYTES`].
    pub const TOO_LARGE: &str = "too_large";
    /// 429: too many requests from this installation or this address; ask later.
    pub const TOO_MANY_REQUESTS: &str = "too_many_requests";
    /// 503: the server cannot answer now; ask later.
    pub const UNAVAILABLE: &str = "unavailable";
}
