//! Sending: each operation 1C made on the device and the device accepted is translated
//! (`maria304_driver::session::canonical`), POSTed to the gateway of the TEST register the
//! device is mapped to, and journalled next to what the device answered.
//!
//! The rules (those of `windows/webcheck-mirror`):
//!
//! * **Order is kept.** Operations are sent in the order they were recorded; an operation the
//!   gateway could not be reached for stops the run — nothing after it is sent ahead of it.
//! * **A key from the recording, never from the content**: `m304mirror:<spool file>:<connection>:
//!   <frame>` — the spool file the connection began in, the tap's connection number, the number
//!   of the client frame that ended the operation. Two identical receipts are two receipts; the
//!   same operation sent again is replayed by the gateway, not issued twice.
//! * **Progress is remembered** in a state file, written after every operation: how many client
//!   frames of each connection are dealt with, the device's check numbers of the receipts the
//!   gateway issued (a later return names its receipt by the device's number), and the
//!   operations whose first attempt found no shift open.
//! * **Only complete lines are read** (`spool`), and on a connection still open only operations
//!   whose answer has ended (`ops`).
//! * **A test register only.** Before its first POST to a register the mirror asks the gateway
//!   (`GET /v1/status/<register>`) and goes on only when it says `"fiscal_mode": "test"`; any
//!   other answer, or none, stops the run before anything is sent.
//!
//! The gateway's refusal of an operation the device accepted is not an error of the run — it is
//! what the run exists to find, and goes to the journal as a divergence. The gateway's "come
//! back" ([`is_gateway_busy`]) is not a refusal: it is waited for, and the same request is sent
//! again.
//!
//! With a heartbeat (`--heartbeat-dir`) the run also counts what it does there and records why
//! it stopped and every divergence (`crate::heartbeat`); without one nothing of that is done.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use maria304_driver::bridge::dto::{CanonicalCommand, CommandType};
use maria304_driver::protocol::{Command, CompBuilder};
use maria304_driver::session::canonical::{
    self, tax_key, Envelope, Maps, Mirrored, Refusal, RefusalReason, Translation,
};
use maria304_driver::session::receipt::{parse_receipt, TaxLetter};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::frames::{self, Assembled, WireFrame};
use crate::heartbeat::{clean_gateway_message, counter, kind, Heartbeat};
use crate::ops::{self, Op, OpKind};
use crate::spool::{self, Connection, Dir, SpoolError};

/// The ingress source the mirror posts under (`POST /v1/ingress/<source>`). The gateway uses it
/// as a label only (audit and trace lines; it is never stored or routed on) and accepts only
/// `webcheck` today — `maria304` is gated off until the emulator's own client is fixed, which is
/// not this rig. So the mirror's requests are labelled `webcheck`; their keys (`m304mirror:…`)
/// say where they come from.
pub const INGRESS_SOURCE: &str = "webcheck";
/// The first part of every key.
pub const KEY_PREFIX: &str = "m304mirror";
/// How many device check numbers of issued receipts are remembered per register.
const CHECKS_KEPT: usize = 5000;

/// What the gateway answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
    /// Its `Retry-After` header as sent, if it had one — read only when the gateway says "come
    /// back" ([`is_gateway_busy`]).
    pub retry_after: Option<String>,
}

/// The gateway, as the runner sees it. A register is the gateway's TEST fiscal number; each has
/// an address of its own.
pub trait Gateway {
    /// POST one command. `Err` = the gateway could not be reached or did not answer with JSON —
    /// NOT a refusal (a refusal is a `Reply` with `ok: false`).
    fn post(&mut self, register: &str, command: &Value) -> Result<Reply, String>;
    /// `GET /v1/status/<register>`.
    fn status(&mut self, register: &str) -> Result<Reply, String>;
    /// Wait `pause` after the gateway said "come back" ([`is_gateway_busy`]), before the same
    /// request is sent again; `true` = a stop was asked for (`stop_requested`), and the wait
    /// ended there. The real gateway sleeps; a stand-in may only note it.
    fn wait_busy(&mut self, pause: Duration, stop_requested: &dyn Fn() -> bool) -> bool {
        sleep_unless_stopped(pause, stop_requested)
    }
}

/// Sleep `pause`, looking every 100 ms whether a stop was asked for; `true` when it was.
pub fn sleep_unless_stopped(pause: Duration, stop_requested: &dyn Fn() -> bool) -> bool {
    const STEP: Duration = Duration::from_millis(100);
    let mut left = pause;
    loop {
        if stop_requested() {
            return true;
        }
        if left.is_zero() {
            return false;
        }
        let step = left.min(STEP);
        std::thread::sleep(step);
        left -= step;
    }
}

/// What `run` and the service (`crate::service`) are started with, checked by `main`.
#[derive(Debug, Clone)]
pub struct Settings {
    /// TEST register → its gateway's address.
    pub gateways: BTreeMap<String, String>,
    pub config: Config,
    /// The tap's spool folder.
    pub folder: PathBuf,
    pub state: PathBuf,
    pub journal: PathBuf,
    pub heartbeat_dir: Option<PathBuf>,
    /// `--from-now`.
    pub from_now: bool,
}

/// The line `run` prints (and the service logs) after a pass.
pub fn pass_line(counts: &Counts) -> Value {
    json!({"pass": counts.to_json()})
}

/// The line `run` prints (and the service logs) when `--from-now` left something recorded out.
pub fn from_now_line(operations_left_out: u64) -> Value {
    json!({"from_now": {"operations_left_out": operations_left_out}})
}

/// The two codes with which the gateway says "come back": answered `503` with a `Retry-After`
/// on every route while it installs a new version of itself (`GATEWAY_UPDATING`) and while a
/// new process of it starts (`GATEWAY_STARTING`). Nothing was recorded for such a request; the
/// client sends the SAME request with the SAME key again. They are the ingress contract's
/// constants (`rust/prro-ingress-contract`: `GATEWAY_UPDATING`, `GATEWAY_STARTING`), written
/// out here: this rig does not depend on that crate.
pub const GATEWAY_BUSY_CODES: [&str; 2] = ["GATEWAY_UPDATING", "GATEWAY_STARTING"];
/// The wait after a "come back" without a `Retry-After` that is a whole number of seconds.
pub const BUSY_WAIT_DEFAULT: Duration = Duration::from_secs(5);
/// The shortest wait a `Retry-After` gives, in seconds: never a busy loop.
pub const BUSY_WAIT_MIN_SECS: u64 = 1;
/// The longest wait a `Retry-After` gives, in seconds: the gateway is asked again at least
/// once a minute.
pub const BUSY_WAIT_MAX_SECS: u64 = 60;
/// How long ONE request waits, in all, for a gateway that keeps saying "come back". An install
/// takes 10–40 s; a failed one with its rollback a few minutes. Past this the request is treated
/// as unanswered: the run stops there, the operation is not done, the next run sends it again.
pub const BUSY_WAIT_CAP: Duration = Duration::from_secs(10 * 60);

/// Whether `reply` is the gateway's "come back" — HTTP `503` with one of
/// [`GATEWAY_BUSY_CODES`] — and so NOT its answer. Any other 503 and any other 5xx is an
/// answer, journalled as before.
pub fn is_gateway_busy(reply: &Reply) -> bool {
    reply.status == 503
        && reply.body["error_code"]
            .as_str()
            .is_some_and(|code| GATEWAY_BUSY_CODES.contains(&code))
}

/// Whether `reply` says the request's document waits for a person's ruling (HTTP `202`
/// `AWAITS_OPERATOR_RULING`): an answer. Unlike `IN_PROGRESS`, asking again does not settle it.
pub fn awaits_a_person(reply: &Reply) -> bool {
    reply.status == 202 && reply.body["error_code"] == json!("AWAITS_OPERATOR_RULING")
}

/// The wait the gateway asked for: its `Retry-After` in whole seconds, within
/// [`BUSY_WAIT_MIN_SECS`]..=[`BUSY_WAIT_MAX_SECS`]; [`BUSY_WAIT_DEFAULT`] without one, or with
/// one that is not a number of seconds.
pub fn busy_wait(retry_after: Option<&str>) -> Duration {
    retry_after
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or(BUSY_WAIT_DEFAULT, |seconds| {
            Duration::from_secs(seconds.clamp(BUSY_WAIT_MIN_SECS, BUSY_WAIT_MAX_SECS))
        })
}

/// How often an unanswered or still-in-progress command is asked again (always the same command,
/// the same key).
#[derive(Debug, Clone, Copy)]
pub struct Retry {
    pub attempts: u32,
    pub pause: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: 5,
            pause: Duration::from_secs(2),
        }
    }
}

/// The explicit mappings: nothing has a default but payment form 0 (see `main`).
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// The device, as the tap's `open` event names it (`HOST:PORT`) → the TEST register.
    pub devices: BTreeMap<String, String>,
    /// The cashier as 1C logs in on the device (`UPAS`, the text after the password, trimmed)
    /// → the cashier as the gateway knows them.
    pub cashiers: BTreeMap<String, String>,
    /// Tax letters and payment forms.
    pub maps: Maps,
}

/// What is remembered between runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// `<spool file>:<connection>` → client frames of it dealt with.
    #[serde(default)]
    pub done: BTreeMap<String, u64>,
    /// TEST register → (the device's check number, the gateway's reference) of receipts both
    /// issued, newest last.
    #[serde(default)]
    pub checks: BTreeMap<String, Vec<(u64, String)>>,
    /// Keys whose first attempt the gateway refused for want of an open shift: the mirror opened
    /// one (`<key>:open`) and the operation goes under `<key>:2`.
    #[serde(default)]
    pub second_attempt: BTreeSet<String>,
    /// TEST registers whose shift is open as far as the mirror's own operations say: the gateway
    /// accepted an opening, a receipt or a service operation (or said the shift was already
    /// open), and no Z since. A register not here: closed, or the mirror saw no opening yet.
    #[serde(default)]
    pub open_shifts: BTreeSet<String>,
    /// `<spool file>:<connection>` → client frames of it before the mirror's start
    /// (`--from-now`): never sent, and not part of the shift compared before a Z.
    #[serde(default)]
    pub from_now: BTreeMap<String, u64>,
    /// `<spool file>:<connection>` → the last missing number of the holes already reported (a
    /// serial link's only).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gaps_seen: BTreeMap<String, u64>,
    /// Unreadable spool lines already counted.
    #[serde(default)]
    pub unreadable_seen: u64,
}

/// Why a run stopped.
#[derive(Debug)]
pub enum Stop {
    /// The gateway did not answer after every retry. Nothing after it was sent.
    GatewayUnreachable {
        what: String,
        reason: String,
    },
    /// The register is not a test one, or the gateway does not say. Nothing was sent to it.
    NotTest {
        register: String,
        reason: String,
        /// The gateway answered for certain: it named another mode, or said the address is not
        /// this register's (`403`). `false`: it did not say (an old gateway, a register not set
        /// up yet, an error of its own) — that can change without the mirror's settings.
        certain: bool,
    },
    /// The state file is there and is not one this program can read as its own.
    StateDamaged {
        path: PathBuf,
        reason: String,
    },
    Spool(SpoolError),
    Io {
        path: PathBuf,
        reason: String,
    },
    /// A stop was asked for ([`Runner::stop_requested`]): what was in progress is not done, and
    /// goes under the same key at the next start. [`Runner::pass`] never returns it.
    Requested,
}

impl Stop {
    /// Waiting and trying again cannot mend it: the settings or the state file must be changed.
    /// Everything else may pass by itself (the gateway down, starting or being updated, a folder
    /// not there yet, a file held by another program).
    pub fn is_permanent(&self) -> bool {
        matches!(
            self,
            Self::NotTest { certain: true, .. } | Self::StateDamaged { .. }
        )
    }
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GatewayUnreachable { what, reason } => write!(
                f,
                "the gateway did not answer for {what}: {reason} — stopped; nothing after it was sent"
            ),
            Self::NotTest {
                register, reason, ..
            } => write!(
                f,
                "register {register} is not a test register as far as its gateway says: {reason} — nothing is sent to it"
            ),
            Self::Spool(error) => write!(f, "{error}"),
            Self::Io { path, reason } | Self::StateDamaged { path, reason } => {
                write!(f, "{}: {reason}", path.display())
            }
            Self::Requested => write!(f, "a stop was asked for"),
        }
    }
}

/// Counts of one pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    /// The gateway accepted, and the sums agree with the device's.
    pub matched: u64,
    /// The gateway refused what the device accepted, or the sums differ.
    pub diverged: u64,
    /// The gateway accepted; the device's sums could not be read to compare.
    pub unverified: u64,
    /// Not sent, by code.
    pub not_mirrored: BTreeMap<String, u64>,
    /// Client frames of no fiscal meaning, and zero receipts on a shift already open.
    pub ignored: u64,
    /// Spool lines that are not spool lines.
    pub unreadable: u64,
    /// Shifts the mirror opened itself.
    pub shift_opened: u64,
    /// Holes found in a serial link's recording: file, connection, the first and the last
    /// missing number.
    pub spool_gaps: Vec<Value>,
}

impl Counts {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "match": self.matched,
            "diverged": self.diverged,
            "unverified": self.unverified,
            "not_mirrored": self.not_mirrored,
            "ignored": self.ignored,
            "unreadable_lines": self.unreadable,
            "shift_opened": self.shift_opened,
        });
        if !self.spool_gaps.is_empty() {
            out["spool_gaps"] = json!(self.spool_gaps);
        }
        out
    }
}

// ── What is sent, decided without the gateway ───────────────────────────

/// An operation: not to be sent (why), nothing lost by not sending it (why), or the request to
/// send.
pub enum Plan {
    Skip { code: String, detail: String },
    Ignore { code: String, detail: String },
    Send(Box<Mirrored>),
}

fn skip(code: &str, detail: impl Into<String>) -> Plan {
    Plan::Skip {
        code: code.to_owned(),
        detail: detail.into(),
    }
}

/// A zero receipt (`NULL`) on a shift the mirror has open: the cash-register program sends two
/// after every Z, and only the first opens a shift.
const SHIFT_ALREADY_OPEN: &str = "SHIFT_ALREADY_OPEN";
/// A Z with no opening before it that the mirror saw (the recording began mid-shift). The name
/// `windows/webcheck-mirror` uses.
const NO_SHIFT_SEEN: &str = "NO_SHIFT_SEEN";
const NO_SHIFT_SEEN_DETAIL: &str =
    "no opening of this shift, and no operation mirrored in it, was seen before the Z";
/// The cash differs from the total by an amount the device may have rounded it by. The
/// translator refuses a receipt under the same name when the gateway could not even take it.
const CASH_ROUNDED: &str = "CASH_ROUNDED";
const CASH_ROUNDED_DETAIL: &str =
    "the cash is above the total by no more than the device may round it: the gateway has it as change";

/// Where a refusal points — no content of the receipt. Tax letters are not content: the key
/// `--tax-map` lacks is named as the command line writes it.
fn refusal_detail(refusal: &Refusal) -> String {
    let place = format!(
        "frame {} ({}), field {}",
        refusal.frame_index, refusal.opcode, refusal.field
    );
    match &refusal.reason {
        RefusalReason::TaxLettersNotMapped(key) => {
            format!("{place}: {} is not in --tax-map", tax_key_text(key))
        }
        _ => place,
    }
}

/// A tax key as `--tax-map` writes it: `-` for a line without tax letters.
fn tax_key_text(key: &str) -> &str {
    if key.is_empty() {
        "-"
    } else {
        key
    }
}

/// The key of an operation.
pub fn key_of(connection: &Connection, op: &Op) -> String {
    format!(
        "{KEY_PREFIX}:{}:{}:{}",
        connection.file, connection.conn, op.frame
    )
}

/// What `op` becomes. `reference`: the gateway's reference of the receipt a return names.
/// `shift_open`: the mirror has the register's shift open already. `rounding`: by how much the
/// device was allowed to round the cash when the operation ended.
pub fn plan(
    config: &Config,
    register: Option<&str>,
    op: &Op,
    key: &str,
    reference: Option<&str>,
    shift_open: bool,
    rounding: Option<u64>,
) -> Plan {
    let Some(register) = register else {
        return skip("DEVICE_NOT_MAPPED", "the device is not in --device-map");
    };
    let mut notes = Vec::new();
    let (frames, text) = match &op.kind {
        OpKind::Cancelled => return skip("CANCELLED", "the receipt was cancelled"),
        OpKind::Unclosed => {
            return skip(
                "RECEIPT_NOT_CLOSED",
                "the connection ended, or a shift command was accepted, with it open",
            )
        }
        OpKind::Refused { opcode, code } => {
            return skip("DEVICE_REFUSED", format!("{opcode}: {code}"))
        }
        OpKind::Unanswered { opcode } => return skip("DEVICE_NO_ANSWER", opcode.clone()),
        OpKind::Gap { what } => {
            return skip(
                "SPOOL_GAP",
                format!("{what}: lines of the recording are missing inside it"),
            )
        }
        OpKind::Receipt { partial: true, .. } => {
            return skip(
                "PARTIAL_RECEIPT",
                "the receipt began before the recording or the connection",
            )
        }
        OpKind::Receipt {
            frames, dropped, ..
        } => {
            if !dropped.is_empty() {
                let refused: Vec<String> = dropped
                    .iter()
                    .map(|(opcode, code)| format!("{opcode} ({code})"))
                    .collect();
                notes.push(format!(
                    "frames the device refused are not part of the receipt: {}",
                    refused.join(", ")
                ));
            }
            (Some(frames), None)
        }
        OpKind::Command { text, .. } => (None, Some(text.as_str())),
    };
    let Some(name) = &op.cashier else {
        return skip(
            "NO_CASHIER",
            "no cashier logged in on the device (UPAS) before it",
        );
    };
    let Some(cashier) = config.cashiers.get(name) else {
        return skip(
            "CASHIER_NOT_MAPPED",
            "the device's cashier is not in --cashier-map",
        );
    };
    let envelope = Envelope {
        fiscal_number: register,
        cashier_id: cashier,
        idempotency_key: key,
    };
    let translated = match (frames, text) {
        (Some(frames), _) => {
            canonical::receipt_rounded(frames, reference, &config.maps, envelope, rounding)
                .map(Box::new)
        }
        (None, Some(text)) => match canonical::command(text, envelope) {
            Ok(Translation::Mirror(mirrored)) => Ok(mirrored),
            Ok(Translation::NotMirrored { opcode, code }) => return skip(code, opcode),
            Ok(Translation::Ignored { opcode }) => return skip("IGNORED", opcode),
            Err(refusal) => Err(refusal),
        },
        (None, None) => return skip("NOTHING", "nothing to send"),
    };
    match translated {
        Ok(mirrored) if mirrored.zero_receipt && shift_open => Plan::Ignore {
            code: SHIFT_ALREADY_OPEN.to_owned(),
            detail: "a zero receipt on a shift already open: not a second opening".to_owned(),
        },
        Ok(mut mirrored) => {
            notes.append(&mut mirrored.notes);
            mirrored.notes = notes;
            Plan::Send(mirrored)
        }
        Err(refusal) => skip(refusal.reason.code(), refusal_detail(&refusal)),
    }
}

/// A short name of the operation for the journal.
fn op_name(op: &Op) -> String {
    match &op.kind {
        OpKind::Receipt { .. } => "receipt".to_owned(),
        OpKind::Cancelled => "cancelled receipt".to_owned(),
        OpKind::Unclosed => "unclosed receipt".to_owned(),
        OpKind::Command { text, .. } => text.chars().take(4).collect(),
        OpKind::Refused { opcode, .. }
        | OpKind::Unanswered { opcode }
        | OpKind::Gap { what: opcode } => opcode.clone(),
    }
}

// ── The device's side ───────────────────────────────────────────────────

/// What the device answered a close with: `COMP` + 90 digits (the layout:
/// `protocol::comp_response`): segment 0 the check number, 1 the sale total, 5 the return total;
/// 3 and 7 the taxes included in the one and in the other.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeviceClose {
    check: u64,
    sale: u64,
    returns: u64,
    /// The taxes included in the receipt, all of them as one sum: segment 7 for a return,
    /// segment 3 otherwise.
    included_tax: u64,
    segments: Vec<u64>,
}

fn device_close(answer: &[String]) -> Option<DeviceClose> {
    let body = answer.iter().find_map(|data| data.strip_prefix("COMP"))?;
    let parsed = CompBuilder::parse_body(body)?;
    let segments = (0..9)
        .filter_map(|i| body.get(i * 10..i * 10 + 10)?.parse().ok())
        .collect();
    Some(DeviceClose {
        check: parsed.check_number,
        sale: parsed.sale_total_kopecks,
        returns: parsed.return_total_kopecks,
        included_tax: if parsed.return_total_kopecks > 0 {
            parsed.return_included_tax_kopecks
        } else {
            parsed.sale_included_tax_kopecks
        },
        segments,
    })
}

/// The device's shift so far, from the recording: what it accepted since its last Z (or since
/// the recording began).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ShiftSums {
    since_z: bool,
    sales: u64,
    returns: u64,
    sale_receipts: u64,
    return_receipts: u64,
    service_in: u64,
    service_out: u64,
    unreadable_closes: u64,
}

impl ShiftSums {
    fn apply(&mut self, op: &Op) {
        match &op.kind {
            OpKind::Receipt { answer, .. } => match device_close(answer) {
                Some(close) => {
                    self.sales += close.sale;
                    self.returns += close.returns;
                    self.sale_receipts += u64::from(close.sale > 0);
                    self.return_receipts += u64::from(close.returns > 0);
                }
                None => self.unreadable_closes += 1,
            },
            OpKind::Command { text, .. } => match Command::parse_text(text) {
                Command::Caioi { sum_kopecks, .. } => self.service_in += sum_kopecks,
                Command::Caioo { sum_kopecks, .. } => self.service_out += sum_kopecks,
                Command::Nrep => {
                    *self = Self {
                        since_z: true,
                        ..Self::default()
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn figures(&self) -> [(&'static str, i64); 6] {
        let at = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        [
            ("sales", at(self.sales)),
            ("returns", at(self.returns)),
            ("sale_receipts", at(self.sale_receipts)),
            ("return_receipts", at(self.return_receipts)),
            ("service_in", at(self.service_in)),
            ("service_out", at(self.service_out)),
        ]
    }
}

/// The same figures from the gateway's X report (`turnover` of `XReportPayload`).
fn gateway_figures(x: &Value) -> [(&'static str, i64); 6] {
    let turnover = &x["turnover"];
    let sum = |list: &str, field: &str| -> i64 {
        turnover[list].as_array().map_or(0, |rows| {
            rows.iter().filter_map(|row| row[field].as_i64()).sum()
        })
    };
    [
        ("sales", sum("payments", "sum_in_kop")),
        ("returns", sum("payments", "sum_out_kop")),
        (
            "sale_receipts",
            turnover["sell_count"].as_i64().unwrap_or(0),
        ),
        (
            "return_receipts",
            turnover["return_count"].as_i64().unwrap_or(0),
        ),
        ("service_in", sum("service_sums", "sum_in_kop")),
        ("service_out", sum("service_sums", "sum_out_kop")),
    ]
}

/// The shift's comparison for the journal, and whether the two agree (`None`: not compared).
fn shift_compare(device: &ShiftSums, x: &Reply) -> (Value, Option<bool>) {
    if x.body["ok"] != json!(true) {
        return (
            json!({"compared": false, "why": "the gateway refused the X report"}),
            None,
        );
    }
    if device.unreadable_closes > 0 {
        return (
            json!({"compared": false,
                   "why": format!("{} close(s) of the device could not be read", device.unreadable_closes)}),
            None,
        );
    }
    let ours = device.figures();
    let theirs = gateway_figures(&x.body);
    let differs: Vec<&str> = ours
        .iter()
        .zip(theirs.iter())
        .filter(|(a, b)| a.1 != b.1)
        .map(|(a, _)| a.0)
        .collect();
    let as_map = |figures: &[(&str, i64)]| -> Value {
        figures
            .iter()
            .map(|(name, value)| ((*name).to_owned(), json!(value)))
            .collect::<serde_json::Map<String, Value>>()
            .into()
    };
    let equal = differs.is_empty();
    (
        json!({
            "compared": true,
            "device_since": if device.since_z { "the device's previous Z" } else { "the start of the recording, or of the mirror (--from-now)" },
            "device": as_map(&ours),
            "gateway": as_map(&theirs),
            "gateway_cash_on_hand_kop": x.body["cash_on_hand_kop"],
            "differs": differs,
        }),
        Some(equal),
    )
}

// ── The runner ──────────────────────────────────────────────────────────

/// How an operation ended.
enum Verdict {
    Match,
    Diverged,
    Unverified,
    NotMirrored(String),
    Ignored,
}

/// How far the mirror is behind the tap, in complete spool lines (reads) not dealt with — the
/// heartbeat's `spool_lines_pending`.
struct Backlog {
    connections: Vec<ConnectionBacklog>,
    pending: Vec<u64>,
}

/// One connection's part of the backlog.
struct ConnectionBacklog {
    /// `[k]`: the highest read number among the frames before client frame `k` (those frames,
    /// the answers to client frame `k - 1` included, are dealt with once `k` client frames
    /// are); the last entry: among all frames.
    dealt_up_to: Vec<Option<u64>>,
    /// The connection's read numbers, ascending.
    reads: Vec<u64>,
    closed: bool,
}

impl ConnectionBacklog {
    fn new(connection: &Connection, frames: &[WireFrame]) -> Self {
        let mut dealt_up_to = Vec::new();
        let mut highest: Option<u64> = None;
        for frame in frames {
            if frame.dir == Dir::C2d {
                dealt_up_to.push(highest);
            }
            highest = Some(highest.map_or(frame.n, |h| h.max(frame.n)));
        }
        dealt_up_to.push(highest);
        let mut reads: Vec<u64> = connection.reads.iter().map(|read| read.n).collect();
        reads.sort_unstable();
        Self {
            dealt_up_to,
            reads,
            closed: connection.closed,
        }
    }

    /// The lines not dealt with when `done` client frames are.
    fn pending(&self, done: u64) -> u64 {
        let clients = self.dealt_up_to.len() - 1;
        let done = usize::try_from(done).unwrap_or(usize::MAX).min(clients);
        if self.closed && done == clients {
            return 0;
        }
        let dealt = match self.dealt_up_to[done] {
            Some(n) => self.reads.partition_point(|&read| read <= n),
            None => 0,
        };
        (self.reads.len() - dealt) as u64
    }
}

impl Backlog {
    /// The backlog as `state` leaves it.
    fn new(connections: &[Connection], assembled: &[Assembled], state: &State) -> Self {
        let mut backlog = Self {
            connections: Vec::new(),
            pending: Vec::new(),
        };
        for (connection, assembled) in connections.iter().zip(assembled) {
            let part = ConnectionBacklog::new(connection, &assembled.frames);
            let done = state.done.get(&done_key(connection)).copied().unwrap_or(0);
            backlog.pending.push(part.pending(done));
            backlog.connections.push(part);
        }
        backlog
    }

    /// Connection `index` has `done` client frames dealt with; the backlog in all.
    fn update(&mut self, index: usize, done: u64) -> u64 {
        self.pending[index] = self.connections[index].pending(done);
        self.pending.iter().sum()
    }

    fn total(&self) -> u64 {
        self.pending.iter().sum()
    }
}

/// A connection's entry in [`State::done`].
fn done_key(connection: &Connection) -> String {
    format!("{}:{}", connection.file, connection.conn)
}

/// The heartbeat's kind for a stop not recorded where it happened.
fn stop_kind(stop: &Stop) -> Option<&'static str> {
    match stop {
        Stop::GatewayUnreachable { .. } => Some(kind::GATEWAY_UNREACHABLE),
        Stop::NotTest { .. } => Some(kind::NOT_TEST_REGISTER),
        Stop::Spool(SpoolError::NewerFormat { .. }) => Some(kind::SPOOL_NEWER_FORMAT),
        Stop::Spool(SpoolError::Io { .. }) => Some(kind::SPOOL_READ_FAILED),
        // The state file and the journal: recorded at the call, which knows which it was.
        Stop::Io { .. } | Stop::StateDamaged { .. } => None,
        // Asked for: not an error.
        Stop::Requested => None,
    }
}

/// What the mirror itself knows of an operation that must not reach the heartbeat even when
/// the gateway's message repeats it: the cashiers (names on the device, ids on the gateway),
/// the goods (names, codes, stamps, discounts), the card data.
fn known_values(config: &Config, op: &Op, command: &CanonicalCommand) -> Vec<String> {
    let mut known: Vec<String> = config
        .cashiers
        .iter()
        .flat_map(|(name, id)| [name.clone(), id.clone()])
        .collect();
    known.extend(op.cashier.clone());
    known.extend(command.cashier_id.clone());
    let payload = &command.payload;
    for line in &payload.goods {
        known.push(line.name.clone());
        known.extend(line.uktzed.clone());
        known.extend(line.barcode.clone());
        known.extend(line.excise_stamps.iter().cloned());
        known.extend(line.discount.as_ref().map(|d| d.name.clone()));
    }
    known.extend(payload.discount.as_ref().map(|d| d.name.clone()));
    for slip in payload
        .payments
        .iter()
        .filter_map(|p| p.acquirer_slip.as_ref())
    {
        known.extend([
            slip.merchant_id.clone(),
            slip.terminal_id.clone(),
            slip.pan.clone(),
            slip.approval_code.clone(),
            slip.transaction_code.clone(),
        ]);
    }
    known
}

/// Why a journalled divergence diverged, as a code: the gateway's error code of the last step
/// when it refused (`HTTP_<status>` if it gave none), else `SHIFT_DIFFERS` (a Z's shift) or
/// `SUMS_DIFFER` (a receipt's sums).
fn divergence_code(record: &Value) -> String {
    let last = record["steps"]
        .as_array()
        .and_then(|steps| steps.last())
        .cloned()
        .unwrap_or(Value::Null);
    if last["ok"] != json!(true) {
        return last["error_code"]
            .as_str()
            .map_or_else(|| format!("HTTP_{}", last["http"]), str::to_owned);
    }
    if record["shift"]["differs"]
        .as_array()
        .is_some_and(|differs| !differs.is_empty())
    {
        "SHIFT_DIFFERS".to_owned()
    } else {
        "SUMS_DIFFER".to_owned()
    }
}

/// A divergence as an error's text: the operation's key and kind, what the device answered (its
/// check number and sums), what the gateway answered (status, error code, its message cleaned
/// of what `known` lists and of long numbers), the sums or the shift figures that differ.
fn divergence_text(record: &Value, known: &[String]) -> String {
    let text = |v: &Value| v.as_str().map_or_else(|| "-".to_owned(), str::to_owned);
    let device = &record["device"];
    let device = if device.is_object() {
        format!(
            "accepted, check {}, sale {}, return {} kop",
            device["check"], device["sale_kopecks"], device["return_kopecks"]
        )
    } else {
        "accepted".to_owned()
    };
    let last = record["steps"]
        .as_array()
        .and_then(|steps| steps.last())
        .cloned()
        .unwrap_or(Value::Null);
    let mut gateway = format!(
        "HTTP {}, {}, {}: {}",
        last["http"],
        if last["ok"] == json!(true) {
            "accepted"
        } else {
            "refused"
        },
        clean_gateway_message(&text(&last["error_code"]), known),
        clean_gateway_message(&text(&last["error_message"]), known),
    );
    let compare = &record["compare"]["gateway"];
    if compare.is_object() {
        gateway.push_str(&format!(
            ", sale {}, return {} kop",
            compare["sale_kopecks"], compare["return_kopecks"]
        ));
    }
    let mut out = format!(
        "{} {}: device {device}; gateway {gateway}",
        text(&record["idempotency_key"]),
        text(&record["op"])
    );
    if let Some(differs) = record["shift"]["differs"].as_array() {
        let figures: Vec<String> = differs
            .iter()
            .filter_map(Value::as_str)
            .map(|name| {
                format!(
                    "{name} {} / {}",
                    record["shift"]["device"][name], record["shift"]["gateway"][name]
                )
            })
            .collect();
        if !figures.is_empty() {
            out.push_str(&format!(
                "; shift differs (device / gateway): {}",
                figures.join(", ")
            ));
        }
    }
    out
}

/// One pass over the spool: everything not yet done is translated, sent and journalled.
pub struct Runner<'a, G: Gateway> {
    pub gateway: &'a mut G,
    pub config: &'a Config,
    pub retry: Retry,
    pub state_path: &'a Path,
    pub journal_path: &'a Path,
    /// Registers whose gateway said `"fiscal_mode": "test"` in this process.
    pub verified: &'a mut BTreeSet<String>,
    /// Where counters and errors are reported, if anywhere (`--heartbeat-dir`).
    pub heartbeat: Option<&'a Heartbeat>,
    /// Whether a stop was asked for (the service; a console run never asks). Looked at before
    /// each operation, before each request and during every wait.
    pub stop_requested: &'a dyn Fn() -> bool,
}

/// [`Runner::stop_requested`] of a run nobody stops but by ending the process.
pub fn never_stopped() -> bool {
    false
}

impl<G: Gateway> Runner<'_, G> {
    /// `Err(Stop::Requested)` once a stop was asked for.
    fn go_on(&self) -> Result<(), Stop> {
        if (self.stop_requested)() {
            Err(Stop::Requested)
        } else {
            Ok(())
        }
    }

    /// Report to the heartbeat, if there is one.
    fn beat(&self, report: impl FnOnce(&Heartbeat)) {
        if let Some(heartbeat) = self.heartbeat {
            report(heartbeat);
        }
    }

    fn load(&self) -> Result<State, Stop> {
        load_state(self.state_path).inspect_err(|stop| {
            self.beat(|h| h.error(kind::STATE_READ_FAILED, &stop.to_string()));
        })
    }

    fn save(&self, state: &State) -> Result<(), Stop> {
        save_state(self.state_path, state).inspect_err(|stop| {
            self.beat(|h| {
                h.add(counter::STATE_WRITES_FAILED, 1);
                h.error(kind::STATE_WRITE_FAILED, &stop.to_string());
            });
        })
    }

    fn journal(&self, record: &Value) -> Result<(), Stop> {
        append_line(self.journal_path, record).inspect_err(|stop| {
            self.beat(|h| {
                h.add(counter::JOURNAL_WRITES_FAILED, 1);
                h.error(kind::JOURNAL_WRITE_FAILED, &stop.to_string());
            });
        })
    }

    /// `--from-now`: with no state file yet, write one that has everything finished in `files`
    /// dealt with, so the next pass sends only what comes after — a receipt still open now goes
    /// when it closes. The number of operations left out, or `None`: a state file is there, and
    /// the run goes on from it.
    pub fn start_from_now(&mut self, files: &[PathBuf]) -> Result<Option<u64>, Stop> {
        let there = self.state_path.try_exists().map_err(|e| Stop::Io {
            path: self.state_path.to_path_buf(),
            reason: e.to_string(),
        })?;
        if there {
            return Ok(None);
        }
        let spool = spool::read(files).map_err(|error| {
            let stop = Stop::Spool(error);
            if let Some(kind) = stop_kind(&stop) {
                self.beat(|h| h.error(kind, &stop.to_string()));
            }
            stop
        })?;
        let mut state = State {
            unreadable_seen: spool.unreadable,
            ..State::default()
        };
        let mut left_out = 0;
        for connection in &spool.connections {
            let assembled = frames::assemble(connection);
            let grouped = ops::group(&assembled, connection.closed);
            left_out += grouped.ops.len() as u64;
            state.from_now.insert(done_key(connection), grouped.settled);
            if let Some(hole) = assembled.holes.last() {
                state.gaps_seen.insert(done_key(connection), hole.to);
            }
        }
        state.done.clone_from(&state.from_now);
        self.save(&state)?;
        Ok(Some(left_out))
    }

    /// Deal with every operation of `files` not yet done (files in the order given). A stop asked
    /// for ends the pass early, the state file written, with what it did until then.
    pub fn pass(&mut self, files: &[PathBuf]) -> Result<Counts, Stop> {
        self.beat(|h| h.add(counter::PASSES, 1));
        self.pass_over(files).inspect_err(|stop| {
            if let Some(kind) = stop_kind(stop) {
                self.beat(|h| h.error(kind, &stop.to_string()));
            }
        })
    }

    fn pass_over(&mut self, files: &[PathBuf]) -> Result<Counts, Stop> {
        let spool = spool::read(files).map_err(Stop::Spool)?;
        let mut state = self.load()?;
        let mut counts = Counts {
            unreadable: spool.unreadable.saturating_sub(state.unreadable_seen),
            ..Counts::default()
        };
        state.unreadable_seen = spool.unreadable;
        self.beat(|h| h.add(counter::UNREADABLE_LINES, counts.unreadable));
        let assembled: Vec<Assembled> = spool.connections.iter().map(frames::assemble).collect();
        // How far behind the tap: only worth working out when someone is told.
        let mut backlog = self
            .heartbeat
            .map(|_| Backlog::new(&spool.connections, &assembled, &state));
        if let Some(backlog) = &backlog {
            self.beat(|h| h.set(counter::SPOOL_LINES_PENDING, backlog.total()));
        }
        // The device's shift per register, rebuilt from the whole recording at every pass.
        let mut shifts: BTreeMap<String, ShiftSums> = BTreeMap::new();
        for (index, connection) in spool.connections.iter().enumerate() {
            match self.connection(
                connection,
                &assembled[index],
                &mut state,
                &mut shifts,
                &mut counts,
                backlog.as_mut().map(|backlog| (backlog, index)),
            ) {
                Err(Stop::Requested) => break,
                other => other?,
            }
        }
        self.save(&state)?;
        Ok(counts)
    }

    /// The backlog after connection `index` has `done` client frames dealt with.
    fn progress(&self, backlog: Option<(&mut Backlog, usize)>, done: u64) {
        if let Some((backlog, index)) = backlog {
            let total = backlog.update(index, done);
            self.beat(|h| h.set(counter::SPOOL_LINES_PENDING, total));
        }
    }

    /// The holes of `connection` not reported yet: counted, said in the heartbeat and in the
    /// pass's line.
    fn report_gaps(
        &self,
        connection: &Connection,
        assembled: &Assembled,
        state: &mut State,
        counts: &mut Counts,
    ) {
        let done_key = done_key(connection);
        for hole in &assembled.holes {
            if state
                .gaps_seen
                .get(&done_key)
                .is_some_and(|seen| hole.to <= *seen)
            {
                continue;
            }
            state.gaps_seen.insert(done_key.clone(), hole.to);
            counts.spool_gaps.push(json!({
                "file": connection.file,
                "conn": connection.conn,
                "from": hole.from,
                "to": hole.to,
            }));
            self.beat(|h| {
                h.add(counter::SPOOL_GAPS, 1);
                h.error(
                    kind::SPOOL_GAP,
                    &format!(
                        "{} connection {}: lines {}..={} are missing from the recording",
                        connection.file, connection.conn, hole.from, hole.to
                    ),
                );
            });
        }
    }

    fn connection(
        &mut self,
        connection: &Connection,
        assembled: &Assembled,
        state: &mut State,
        shifts: &mut BTreeMap<String, ShiftSums>,
        counts: &mut Counts,
        mut backlog: Option<(&mut Backlog, usize)>,
    ) -> Result<(), Stop> {
        let done_key = done_key(connection);
        let start = state.done.get(&done_key).copied().unwrap_or(0);
        let grouped = ops::group(assembled, connection.closed);
        self.report_gaps(connection, assembled, state, counts);
        let register = connection
            .device
            .as_deref()
            .and_then(|device| self.config.devices.get(device))
            .cloned();
        let from_now = state.from_now.get(&done_key).copied().unwrap_or(0);
        let rounding = ops::cash_rounding(&assembled.frames);
        for op in grouped.ops.iter().filter(|op| op.frame >= from_now) {
            let before = register
                .as_ref()
                .map(|register| shifts.entry(register.clone()).or_default().clone());
            if let Some(register) = &register {
                shifts.entry(register.clone()).or_default().apply(op);
            }
            if op.frame < start {
                continue;
            }
            self.go_on()?;
            let record = self.one(
                connection,
                op,
                register.as_deref(),
                before.unwrap_or_default(),
                ops::cash_rounding_at(&rounding, op.frame),
                state,
                counts,
            )?;
            self.journal(&record)?;
            state.done.insert(done_key.clone(), op.frame + 1);
            self.save(state)?;
            self.progress(backlog.as_mut().map(|(b, i)| (&mut **b, *i)), op.frame + 1);
        }
        let settled = grouped
            .settled
            .max(state.done.get(&done_key).copied().unwrap_or(0));
        let ignored = grouped
            .ignored
            .iter()
            .filter(|(frame, _)| *frame >= start && *frame < settled)
            .count() as u64;
        counts.ignored += ignored;
        self.beat(|h| h.add(counter::IGNORED, ignored));
        if settled > start {
            state.done.insert(done_key, settled);
        }
        self.progress(backlog, settled);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn one(
        &mut self,
        connection: &Connection,
        op: &Op,
        register: Option<&str>,
        shift_before: ShiftSums,
        rounding: Option<u64>,
        state: &mut State,
        counts: &mut Counts,
    ) -> Result<Value, Stop> {
        let key = key_of(connection, op);
        let mut record = json!({
            "ts": op.ts,
            "file": connection.file,
            "conn": connection.conn,
            "frame": op.frame,
            "op": op_name(op),
            "idempotency_key": key,
        });
        let reference = match (&op.kind, register) {
            (
                OpKind::Receipt {
                    return_ref: Some(text),
                    ..
                },
                Some(register),
            ) => text
                .trim()
                .parse::<u64>()
                .ok()
                .and_then(|check| lookup(state, register, check)),
            _ => None,
        };
        let mut known = Vec::new();
        let shift_open = register.is_some_and(|register| state.open_shifts.contains(register));
        let planned = plan(
            self.config,
            register,
            op,
            &key,
            reference.as_deref(),
            shift_open,
            rounding,
        );
        let verdict = match planned {
            Plan::Skip { code, detail } => {
                record["code"] = json!(code);
                record["detail"] = json!(detail);
                Verdict::NotMirrored(code)
            }
            Plan::Ignore { code, detail } => {
                record["code"] = json!(code);
                record["detail"] = json!(detail);
                Verdict::Ignored
            }
            Plan::Send(mirrored) => {
                let register = register.expect("a plan to send has a register");
                record["notes"] = json!(mirrored.notes);
                if self.heartbeat.is_some() {
                    known = known_values(self.config, op, &mirrored.command);
                }
                let verdict = self.send_planned(
                    &key,
                    register,
                    op,
                    &mirrored,
                    shift_before,
                    state,
                    &mut record,
                )?;
                note_shift(state, register, mirrored.command.command_type, &record);
                verdict
            }
        };
        if record.get("actions").is_some() {
            counts.shift_opened += 1;
            self.beat(|h| h.add(counter::SHIFT_OPENED, 1));
        }
        let result = match verdict {
            Verdict::Match => {
                counts.matched += 1;
                "match"
            }
            Verdict::Diverged => {
                counts.diverged += 1;
                "diverged"
            }
            Verdict::Unverified => {
                counts.unverified += 1;
                "unverified"
            }
            Verdict::NotMirrored(code) => {
                self.beat(|h| h.add_code(counter::NOT_MIRRORED_BY, &code));
                *counts.not_mirrored.entry(code).or_default() += 1;
                "not_mirrored"
            }
            Verdict::Ignored => {
                counts.ignored += 1;
                "ignored"
            }
        };
        record["result"] = json!(result);
        self.beat(|h| {
            h.add(result, 1);
            if result != counter::NOT_MIRRORED && result != counter::IGNORED {
                h.add(counter::OPERATIONS_POSTED, 1);
            }
            if result == counter::DIVERGED {
                h.add_code(counter::DIVERGED_BY, &divergence_code(&record));
                h.error(kind::DIVERGED, &divergence_text(&record, &known));
            }
        });
        Ok(record)
    }

    #[allow(clippy::too_many_arguments)]
    fn send_planned(
        &mut self,
        key: &str,
        register: &str,
        op: &Op,
        mirrored: &Mirrored,
        shift_before: ShiftSums,
        state: &mut State,
        record: &mut Value,
    ) -> Result<Verdict, Stop> {
        let command = serde_json::to_value(&mirrored.command).expect("a request serialises");
        let cashier = mirrored.command.cashier_id.clone().unwrap_or_default();
        match mirrored.command.command_type {
            CommandType::Sell | CommandType::Return | CommandType::CashAdvanceEpz => {
                let steps =
                    self.send_opening_shift(register, key, &command, &cashier, state, record)?;
                let accepted = steps.last().is_some_and(|step| step["ok"] == json!(true));
                let answer: &[String] = match &op.kind {
                    OpKind::Receipt { answer, .. } => answer,
                    _ => &[],
                };
                let device = device_close(answer);
                let gateway = steps.last().cloned().unwrap_or(Value::Null);
                record["steps"] = json!(steps);
                if let Some(device) = &device {
                    record["device"] = json!({
                        "check": device.check,
                        "sale_kopecks": device.sale,
                        "return_kopecks": device.returns,
                        "segments": device.segments,
                    });
                }
                if !accepted {
                    return Ok(Verdict::Diverged);
                }
                if let (Some(device), CommandType::Sell, Some(reference)) = (
                    &device,
                    mirrored.command.command_type,
                    gateway["fiscal_id"].as_str(),
                ) {
                    remember(state, register, device.check, reference);
                }
                let Some(device) = device else {
                    return Ok(Verdict::Unverified);
                };
                if mirrored.command.command_type == CommandType::CashAdvanceEpz {
                    // What the device's close of a cash withdrawal says is not known yet.
                    return Ok(Verdict::Unverified);
                }
                let theirs = (
                    gateway["sale_total_kopecks"].as_u64(),
                    gateway["return_total_kopecks"].as_u64(),
                );
                let equal = theirs == (Some(device.sale), Some(device.returns));
                // The device's included tax is written down only: the gateway's answer does not
                // carry the document's tax sum, so there is nothing to hold it against.
                record["compare"] = json!({
                    "device": {"sale_kopecks": device.sale, "return_kopecks": device.returns,
                               "included_tax_kopecks": device.included_tax},
                    "gateway": {"sale_kopecks": theirs.0, "return_kopecks": theirs.1},
                });
                if equal && mirrored.cash_rounded {
                    record["code"] = json!(CASH_ROUNDED);
                    record["detail"] = json!(CASH_ROUNDED_DETAIL);
                    return Ok(Verdict::Unverified);
                }
                Ok(if equal {
                    Verdict::Match
                } else {
                    Verdict::Diverged
                })
            }
            CommandType::ZReport => {
                let shift_seen = state.open_shifts.contains(register);
                self.z_report(
                    register,
                    key,
                    &command,
                    &cashier,
                    &shift_before,
                    shift_seen,
                    record,
                )
            }
            CommandType::XReport => {
                let reply = self.send(register, &command)?;
                let step = step_record(&command, &reply);
                let accepted = step["ok"] == json!(true);
                record["steps"] = json!([step]);
                Ok(if accepted {
                    Verdict::Match
                } else {
                    Verdict::Diverged
                })
            }
            CommandType::ShiftOpen => {
                let reply = self.send(register, &command)?;
                let step = step_record(&command, &reply);
                let accepted = step["ok"] == json!(true);
                let already_open = step["error_code"] == json!("SHIFT_ALREADY_OPEN");
                record["steps"] = json!([step]);
                if accepted {
                    Ok(Verdict::Match)
                } else if already_open && mirrored.zero_receipt {
                    if let Some(notes) = record["notes"].as_array_mut() {
                        notes.push(json!(
                            "a zero receipt with the shift already open on both sides"
                        ));
                    }
                    Ok(Verdict::Match)
                } else {
                    Ok(Verdict::Diverged)
                }
            }
            _ => {
                let steps =
                    self.send_opening_shift(register, key, &command, &cashier, state, record)?;
                let accepted = steps.last().is_some_and(|step| step["ok"] == json!(true));
                record["steps"] = json!(steps);
                Ok(if accepted {
                    Verdict::Match
                } else {
                    Verdict::Diverged
                })
            }
        }
    }

    /// A Z report: the gateway's X report first (the shift compared with the device's from the
    /// recording), then the Z. A Z never opens a shift. When the mirror saw no opening
    /// (`shift_seen` false) and the gateway says it has no shift open either, the Z is not sent:
    /// `NO_SHIFT_SEEN`, not a divergence.
    #[allow(clippy::too_many_arguments)]
    fn z_report(
        &mut self,
        register: &str,
        key: &str,
        command: &Value,
        cashier: &str,
        shift_before: &ShiftSums,
        shift_seen: bool,
        record: &mut Value,
    ) -> Result<Verdict, Stop> {
        let x = companion(register, cashier, &format!("{key}:x"), "ZREP");
        let x_reply = self.send(register, &x)?;
        if !shift_seen && x_reply.body["error_code"] == json!("NO_OPEN_SHIFT") {
            record["steps"] = json!([step_record(&x, &x_reply)]);
            record["code"] = json!(NO_SHIFT_SEEN);
            record["detail"] = json!(NO_SHIFT_SEEN_DETAIL);
            return Ok(Verdict::NotMirrored(NO_SHIFT_SEEN.to_owned()));
        }
        let (shift, equal) = shift_compare(shift_before, &x_reply);
        let mut steps = vec![step_record(&x, &x_reply)];
        record["shift"] = shift;
        let reply = self.send(register, command)?;
        steps.push(step_record(command, &reply));
        let accepted = steps.last().is_some_and(|step| step["ok"] == json!(true));
        record["steps"] = json!(steps);
        Ok(match (accepted, equal) {
            (false, _) | (true, Some(false)) => Verdict::Diverged,
            (true, Some(true)) => Verdict::Match,
            (true, None) => Verdict::Unverified,
        })
    }

    /// Send `command`; when the gateway answers that no shift is open, open one (under
    /// `<key>:open`, journalled as the mirror's own action) and send the command again under
    /// `<key>:2`. The second attempt is remembered BEFORE the shift is opened, so a restart in
    /// between replays the opening and sends `<key>:2` — never `<key>` again, which the gateway
    /// now answers with its stored refusal.
    fn send_opening_shift(
        &mut self,
        register: &str,
        key: &str,
        command: &Value,
        cashier: &str,
        state: &mut State,
        record: &mut Value,
    ) -> Result<Vec<Value>, Stop> {
        let mut steps = Vec::new();
        if !state.second_attempt.contains(key) {
            let reply = self.send(register, command)?;
            steps.push(step_record(command, &reply));
            if reply.body["error_code"] != json!("NO_OPEN_SHIFT") {
                return Ok(steps);
            }
            state.second_attempt.insert(key.to_owned());
            self.save(state)?;
        }
        let open = companion(register, cashier, &format!("{key}:open"), "nrep");
        let opened = self.send(register, &open)?;
        record["actions"] = json!([{
            "action": "shift_open",
            "why": "the gateway had no shift open for an operation the device accepted",
            "step": step_record(&open, &opened),
        }]);
        let mut again = command.clone();
        again["idempotency_key"] = json!(format!("{key}:2"));
        let reply = self.send(register, &again)?;
        steps.push(step_record(&again, &reply));
        Ok(steps)
    }

    /// POST one command, asking again while the gateway is unreachable or still working, and
    /// after the wait it asked for while it says "come back" ([`is_gateway_busy`]) — always the
    /// same command, the same key. A stop asked for is seen before each POST and in every wait,
    /// never after an answer: an answer that came is always used.
    fn send(&mut self, register: &str, command: &Value) -> Result<Reply, Stop> {
        self.verify(register)?;
        let unreachable = |reason: String| Stop::GatewayUnreachable {
            what: command["idempotency_key"]
                .as_str()
                .unwrap_or("a command")
                .to_owned(),
            reason,
        };
        let mut last = String::new();
        let mut unanswered: u32 = 0;
        let mut waited = Duration::ZERO;
        // This POST repeats one that got no answer, or a 202.
        let mut repeat = false;
        loop {
            if repeat {
                sleep_unless_stopped(self.retry.pause, self.stop_requested);
            }
            self.go_on()?;
            self.beat(|h| {
                h.add(counter::COMMANDS_POSTED, 1);
                if repeat {
                    h.add(counter::RETRIES, 1);
                }
            });
            match self.gateway.post(register, command) {
                // 202 = accepted, not finished: the same request again returns the outcome —
                // unless the document waits for a person ([`awaits_a_person`]).
                Ok(reply) if reply.status == 202 && !awaits_a_person(&reply) => {
                    "still in progress (202)".clone_into(&mut last);
                }
                // "Come back": nothing was recorded — not an answer, not a retry; the same
                // request again once the gateway's wait is over.
                Ok(reply) if is_gateway_busy(&reply) => {
                    self.wait_as_asked(&reply, &mut waited, &unreachable)?;
                    repeat = false;
                    continue;
                }
                Ok(reply) => {
                    if (500..=599).contains(&reply.status) {
                        self.beat(|h| h.add(counter::GATEWAY_5XX, 1));
                    }
                    return Ok(reply);
                }
                Err(reason) => last = reason,
            }
            self.go_on()?;
            unanswered += 1;
            if unanswered >= self.retry.attempts.max(1) {
                return Err(unreachable(last));
            }
            repeat = true;
        }
    }

    /// The gateway said "come back": wait as it asked ([`busy_wait`]), counted — unless this
    /// request's waits would then pass [`BUSY_WAIT_CAP`] in all: `unreachable` of why it is
    /// unanswered. A stop asked for ends the wait.
    fn wait_as_asked(
        &mut self,
        reply: &Reply,
        waited: &mut Duration,
        unreachable: &dyn Fn(String) -> Stop,
    ) -> Result<(), Stop> {
        let pause = busy_wait(reply.retry_after.as_deref());
        if *waited + pause > BUSY_WAIT_CAP {
            return Err(unreachable(format!(
                "it still answers HTTP 503 {} after {} s of waiting",
                reply.body["error_code"].as_str().unwrap_or("?"),
                waited.as_secs()
            )));
        }
        *waited += pause;
        self.beat(|h| h.add(counter::GATEWAY_BUSY_WAITS, 1));
        if self.gateway.wait_busy(pause, self.stop_requested) {
            return Err(Stop::Requested);
        }
        Ok(())
    }

    /// The register is a TEST one, as its gateway says — asked once per process, before the
    /// first POST to it. Fails closed: any answer but `"fiscal_mode": "test"` stops the run. A
    /// "come back" ([`is_gateway_busy`]) is no answer: waited for and asked again.
    fn verify(&mut self, register: &str) -> Result<(), Stop> {
        if self.verified.contains(register) {
            return Ok(());
        }
        let unreachable = |reason: String| Stop::GatewayUnreachable {
            what: format!("GET /v1/status/{register}"),
            reason,
        };
        let mut waited = Duration::ZERO;
        let reply = loop {
            self.go_on()?;
            let reply = match self.gateway.status(register) {
                Ok(reply) => reply,
                Err(reason) => {
                    self.go_on()?;
                    return Err(unreachable(reason));
                }
            };
            if !is_gateway_busy(&reply) {
                break reply;
            }
            self.wait_as_asked(&reply, &mut waited, &unreachable)?;
        };
        let not_test = |certain: bool, reason: String| Stop::NotTest {
            register: register.to_owned(),
            reason,
            certain,
        };
        match (reply.status, reply.body.get("fiscal_mode").and_then(Value::as_str)) {
            (200, Some("test")) => {
                self.verified.insert(register.to_owned());
                Ok(())
            }
            (status, Some(mode)) => Err(not_test(mode != "test", format!(
                "its status answer (HTTP {status}) says fiscal_mode {mode:?}"
            ))),
            (403, None) => Err(not_test(true, format!(
                "HTTP 403 {}: the address of --gateway-map is another register's",
                reply.body["error_code"].as_str().unwrap_or("-")
            ))),
            (status, None) => Err(not_test(false, format!(
                "its status answer (HTTP {status}) does not say the fiscal mode (a gateway too old to say it, or not that register's gateway)"
            ))),
        }
    }
}

/// A command the mirror sends of its own accord (`ZREP` → the X report before a Z, `nrep` →
/// a shift open), built by the same translator.
fn companion(register: &str, cashier: &str, key: &str, text: &str) -> Value {
    let envelope = Envelope {
        fiscal_number: register,
        cashier_id: cashier,
        idempotency_key: key,
    };
    match canonical::command(text, envelope) {
        Ok(Translation::Mirror(mirrored)) => {
            serde_json::to_value(&mirrored.command).expect("a request serialises")
        }
        other => unreachable!("{text} always translates: {other:?}"),
    }
}

/// What goes to the journal about one POST: which command, and what the gateway said. The
/// command's payload (the receipt) is NOT copied.
fn step_record(command: &Value, reply: &Reply) -> Value {
    let body = &reply.body;
    let mut record = json!({
        "command_type": command["command_type"],
        "idempotency_key": command["idempotency_key"],
        "http": reply.status,
        "ok": body["ok"] == json!(true),
    });
    for field in [
        "document_state",
        "fiscal_id",
        "issued_offline",
        "sale_total_kopecks",
        "return_total_kopecks",
        "error_code",
        "error_message",
        "cash_on_hand_kop",
    ] {
        if !body[field].is_null() {
            record[field] = body[field].clone();
        }
    }
    record
}

/// Whether the register's shift is open after an operation of `command_type`, from the gateway's
/// last answer in `record`. An X report changes nothing.
fn note_shift(state: &mut State, register: &str, command_type: CommandType, record: &Value) {
    if command_type == CommandType::XReport {
        return;
    }
    let Some(last) = record["steps"].as_array().and_then(|steps| steps.last()) else {
        return;
    };
    let open = match last["error_code"].as_str() {
        Some("NO_OPEN_SHIFT") => false,
        Some("SHIFT_ALREADY_OPEN") => true,
        _ if last["ok"] == json!(true) => command_type != CommandType::ZReport,
        // Any other refusal says nothing of the shift.
        _ => return,
    };
    if open {
        state.open_shifts.insert(register.to_owned());
    } else {
        state.open_shifts.remove(register);
    }
}

fn remember(state: &mut State, register: &str, check: u64, reference: &str) {
    let list = state.checks.entry(register.to_owned()).or_default();
    list.retain(|(number, _)| *number != check);
    list.push((check, reference.to_owned()));
    if list.len() > CHECKS_KEPT {
        let extra = list.len() - CHECKS_KEPT;
        list.drain(..extra);
    }
}

fn lookup(state: &State, register: &str, check: u64) -> Option<String> {
    state
        .checks
        .get(register)?
        .iter()
        .rev()
        .find(|(number, _)| *number == check)
        .map(|(_, reference)| reference.clone())
}

pub fn load_state(path: &Path) -> Result<State, Stop> {
    let damaged = |why: String| {
        let reason = format!(
            "the state file is damaged ({why}); delete it to start the spool over — sent \
             operations are replayed by the gateway, not issued twice"
        );
        Stop::StateDamaged {
            path: path.to_path_buf(),
            reason,
        }
    };
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| damaged(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        // Not UTF-8.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Err(damaged(e.to_string())),
        Err(e) => Err(Stop::Io {
            path: path.to_path_buf(),
            reason: e.to_string(),
        }),
    }
}

fn save_state(path: &Path, state: &State) -> Result<(), Stop> {
    let failed = |e: std::io::Error| Stop::Io {
        path: path.to_path_buf(),
        reason: e.to_string(),
    };
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let text = serde_json::to_string(state).expect("the state is plain maps");
    std::fs::write(&temporary, text).map_err(failed)?;
    std::fs::rename(&temporary, path).map_err(failed)
}

fn append_line(path: &Path, record: &Value) -> Result<(), Stop> {
    let failed = |e: std::io::Error| Stop::Io {
        path: path.to_path_buf(),
        reason: e.to_string(),
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(failed)?;
    writeln!(file, "{record}").map_err(failed)
}

// ── Dry run ──────────────────────────────────────────────────────────────

/// What `translate` found: one line per operation (with the request, so with receipt content),
/// and the counts.
#[derive(Debug, Default)]
pub struct Translated {
    pub lines: Vec<Value>,
    pub summary: BTreeMap<String, u64>,
    pub unreadable: u64,
    pub vocabulary: Vocabulary,
}

/// One word of the recording the operator maps on the command line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Word {
    /// Operations it stands in (an operation with it twice counts once).
    pub operations: u64,
    /// The command line maps it.
    pub mapped: bool,
}

/// What the recording needs mapped: the words of the receipts and the commands on their own the
/// device accepted, each as the command line writes it. The cashier NAMES are here, so this goes
/// to `translate`'s output only — never to the journal or the heartbeat.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Vocabulary {
    /// `--cashier-map`: the names logged in on the device.
    pub cashiers: BTreeMap<String, Word>,
    /// `--tax-map`: the lines' tax letters in calculation order, `-` for none.
    pub tax_keys: BTreeMap<String, Word>,
    /// `--pay-map`: the device's payment forms.
    pub payment_forms: BTreeMap<u8, Word>,
}

impl Vocabulary {
    fn add(&mut self, op: &Op, config: &Config) {
        fn count<K: Ord>(words: &mut BTreeMap<K, Word>, word: K, mapped: bool) {
            let entry = words.entry(word).or_default();
            entry.operations += 1;
            entry.mapped = mapped;
        }
        let frames = match &op.kind {
            OpKind::Receipt {
                frames,
                partial: false,
                ..
            } => Some(frames),
            OpKind::Command { .. } => None,
            _ => return,
        };
        if let Some(name) = &op.cashier {
            let mapped = config.cashiers.contains_key(name);
            count(&mut self.cashiers, name.clone(), mapped);
        }
        let Some(receipt) = frames.and_then(|frames| parse_receipt(frames).ok()) else {
            return;
        };
        // A character that is no tax letter cannot be mapped (`UNKNOWN_TAX_LETTER`).
        let keys: BTreeSet<String> = receipt
            .lines
            .iter()
            .filter(|line| {
                line.taxes
                    .iter()
                    .all(|tax| matches!(tax, TaxLetter::Group(_)))
            })
            .filter_map(|line| tax_key(line).ok())
            .collect();
        for key in keys {
            let mapped = config.maps.tax.contains_key(&key);
            count(&mut self.tax_keys, tax_key_text(&key).to_owned(), mapped);
        }
        let forms: BTreeSet<u8> = receipt
            .close
            .iter()
            .flat_map(|close| close.payments.iter().map(|payment| payment.form))
            .collect();
        for form in forms {
            let mapped = config.maps.payment.contains_key(&form);
            count(&mut self.payment_forms, form, mapped);
        }
    }
}

/// What every operation of `files` would send, without a gateway. A return goes without a
/// reference here: the gateway's number of the receipt it names is known only when running. Which
/// shift is open is taken from the recording: open after an opening, a receipt or a service
/// operation that would be sent (`run` opens the shift for those itself), closed after a Z.
pub fn translate(files: &[PathBuf], config: &Config) -> Result<Translated, SpoolError> {
    let spool = spool::read(files)?;
    let mut out = Translated {
        unreadable: spool.unreadable,
        ..Translated::default()
    };
    let mut open_shifts: BTreeSet<&str> = BTreeSet::new();
    for connection in &spool.connections {
        let assembled = frames::assemble(connection);
        let grouped = ops::group(&assembled, connection.closed);
        let register = connection
            .device
            .as_deref()
            .and_then(|device| config.devices.get(device))
            .map(String::as_str);
        *out.summary.entry("ignored".to_owned()).or_default() += grouped.ignored.len() as u64;
        let rounding = ops::cash_rounding(&assembled.frames);
        for op in &grouped.ops {
            let key = key_of(connection, op);
            let mut line = json!({
                "ts": op.ts,
                "file": connection.file,
                "conn": connection.conn,
                "frame": op.frame,
                "op": op_name(op),
            });
            out.vocabulary.add(op, config);
            let shift_open = register.is_some_and(|register| open_shifts.contains(register));
            let rounding = ops::cash_rounding_at(&rounding, op.frame);
            let mut planned = plan(config, register, op, &key, None, shift_open, rounding);
            let sent = match &planned {
                Plan::Send(mirrored) => Some(mirrored.command.command_type),
                _ => None,
            };
            match (sent, register) {
                (None | Some(CommandType::XReport), _) | (_, None) => {}
                (Some(CommandType::ZReport), Some(register)) => {
                    if !open_shifts.remove(register) {
                        planned = skip(NO_SHIFT_SEEN, NO_SHIFT_SEEN_DETAIL);
                    }
                }
                (Some(_), Some(register)) => {
                    open_shifts.insert(register);
                }
            }
            let bucket = match planned {
                Plan::Skip { code, detail } => {
                    line["outcome"] = json!("not_mirrored");
                    line["code"] = json!(code);
                    line["detail"] = json!(detail);
                    format!("not_mirrored:{code}")
                }
                Plan::Ignore { code, detail } => {
                    line["outcome"] = json!("ignored");
                    line["code"] = json!(code);
                    line["detail"] = json!(detail);
                    format!("ignored:{code}")
                }
                Plan::Send(mirrored) => {
                    line["outcome"] = json!("mirror");
                    line["notes"] = json!(mirrored.notes);
                    line["command"] =
                        serde_json::to_value(&mirrored.command).expect("a request serialises");
                    format!(
                        "mirror:{}",
                        line["command"]["command_type"].as_str().unwrap_or("?")
                    )
                }
            };
            *out.summary.entry(bucket).or_default() += 1;
            out.lines.push(line);
        }
    }
    Ok(out)
}

// ── The real gateway ─────────────────────────────────────────────────────

/// The gateway over HTTP: each register at its own address (`--gateway-map`).
#[derive(Clone)]
pub struct HttpGateway {
    by_register: BTreeMap<String, String>,
    agent: ureq::Agent,
}

impl HttpGateway {
    pub fn new(by_register: BTreeMap<String, String>, timeout: Duration) -> Self {
        Self {
            by_register,
            agent: ureq::AgentBuilder::new().timeout(timeout).build(),
        }
    }

    fn base(&self, register: &str) -> Result<&str, String> {
        self.by_register
            .get(register)
            .map(|base| base.trim_end_matches('/'))
            .ok_or_else(|| format!("no --gateway-map address for register {register}"))
    }
}

impl Gateway for HttpGateway {
    fn post(&mut self, register: &str, command: &Value) -> Result<Reply, String> {
        let url = format!("{}/v1/ingress/{INGRESS_SOURCE}", self.base(register)?);
        reply_of(
            self.agent
                .post(&url)
                .set("Content-Type", "application/json")
                .send_string(&command.to_string()),
        )
    }

    fn status(&mut self, register: &str) -> Result<Reply, String> {
        let url = format!("{}/v1/status/{register}", self.base(register)?);
        reply_of(self.agent.get(&url).call())
    }
}

fn reply_of(result: Result<ureq::Response, ureq::Error>) -> Result<Reply, String> {
    // An answer's `Retry-After` header, as sent.
    let retry_after = |response: &ureq::Response| response.header("Retry-After").map(str::to_owned);
    let (status, retry_after, text) = match result {
        Ok(response) => (
            response.status(),
            retry_after(&response),
            response.into_string(),
        ),
        // A refusal (4xx / 5xx) is an answer too — its body says why.
        Err(ureq::Error::Status(status, response)) => {
            (status, retry_after(&response), response.into_string())
        }
        Err(e) => return Err(e.to_string()),
    };
    let text = text.map_err(|e| format!("reading the gateway's answer failed: {e}"))?;
    let body = serde_json::from_str(&text)
        .map_err(|_| format!("the gateway answered HTTP {status} without JSON"))?;
    Ok(Reply {
        status,
        body,
        retry_after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_close_is_read_by_the_devices_layout() {
        let close = |body: CompBuilder| {
            device_close(&[format!("COMP{}", body.to_body())]).expect("a close reads")
        };
        // A sale with tax in it: the tax is not a return.
        let sale = close(CompBuilder::new(42, 11_000, 0).with_included_tax(1_833, 0));
        assert_eq!((sale.check, sale.sale, sale.returns), (42, 11_000, 0));
        assert_eq!(sale.included_tax, 1_833);
        assert_eq!(sale.segments, vec![42, 11_000, 0, 1_833, 0, 0, 0, 0, 0]);
        let ret = close(CompBuilder::new(43, 0, 600).with_included_tax(0, 100));
        assert_eq!((ret.check, ret.sale, ret.returns), (43, 0, 600));
        assert_eq!(ret.included_tax, 100);
        assert_eq!(ret.segments, vec![43, 0, 0, 0, 0, 600, 0, 100, 0]);
        assert_eq!(device_close(&["COMP123".to_owned()]), None);
        assert_eq!(device_close(&["DONE".to_owned()]), None);
    }

    #[test]
    fn check_numbers_are_kept_newest_last_and_capped() {
        let mut state = State::default();
        for check in 0..(CHECKS_KEPT as u64 + 3) {
            remember(&mut state, "T", check, &format!("R{check}"));
        }
        remember(&mut state, "T", 7, "again");
        assert_eq!(state.checks["T"].len(), CHECKS_KEPT);
        assert_eq!(lookup(&state, "T", 7).as_deref(), Some("again"));
        assert_eq!(lookup(&state, "T", 1), None, "the oldest went");
        assert_eq!(lookup(&state, "OTHER", 7), None);
    }
}
