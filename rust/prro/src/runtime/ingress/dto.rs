//! W3 — ingress DTOs (wire contract with `maria304_driver`).
//!
//! Mirrors `rust/maria304_driver/src/bridge/dto.rs` field-by-field.
//! The two crates do NOT share a DTO crate by design (per plan §3 W3
//! Trade-off): `prro` is the system-of-record and must not depend on
//! a driver-binary crate, and reverse dep (driver → prro) would pull
//! the entire DB layer.  The wire contract is guarded by parity
//! fixtures in `tests/ingress_dto_parity.rs` — rename in either side
//! breaks the test.
//!
//! # Mapper emits WIRE shape; the SIGNER shape is produced by `convert`
//!
//! [`to_canonical_fiscal_command`] still populates
//! `CanonicalFiscalCommand.payload_json` with the **driver-wire-shape
//! canonical JSON of `cmd.payload`** (the `ReceiptPayload` struct, BTreeMap-
//! sorted).  That is intentionally NOT the shape `services/write_path/
//! stage_sign.rs::parse_payload` consumes (`#[serde(deny_unknown_fields)]`
//! over `CheckJson` / `ZReportJson` / `ShiftOpenJson`, whose fields differ by
//! name AND data — `price_kop` vs `price_kopecks`, `quantity_thousandths` vs
//! `quantity_milli`, `ZReportJson.sell_count` derived from the ledger, etc.).
//!
//! The W3 "gap" between these shapes is **CLOSED** (RS-2):
//!   - [`runtime::ingress::convert::convert_to_signer_payload`] (piece-2a)
//!     converts a non-Z signable command's wire payload to the signer-ready
//!     shape (and recomputes `payload_sha256_canonical` over the CONVERTED
//!     JSON) — the RS-2 handler does this BEFORE the inbox write.
//!   - `ZReport` / `ShiftClose` keep their WIRE intent in the inbox (NOT
//!     pre-aggregated) so RS-3 can run the ledger Z-aggregation behind its
//!     single-writer quiescence/drain barrier (the aggregation reads
//!     `fiscal_documents` + `node_state`, which a mapper must not).
//!   - The parity tests in `tests/ingress_dto_parity.rs` now carry POSITIVE
//!     assertions: a SELL (with `article_code`) converts to a `CheckJson` that
//!     PARSES THROUGH `stage_sign`'s validator
//!     (`sell_fixture_converts_to_stage_sign_ready_payload`), and the
//!     unsupported / read-only command types are rejected at the ingress
//!     boundary by `classify_command` BEFORE convert/sign.
//!
//! [`to_canonical_fiscal_command`]: crate::runtime::ingress::dto::to_canonical_fiscal_command
//! [`runtime::ingress::convert::convert_to_signer_payload`]: crate::runtime::ingress::convert::convert_to_signer_payload

use crate::db::models::enums::DocType;
use crate::db::models::ids::{CashierId, CashierIdError};
use crate::runtime::ingress::seam::OfflineIssue;
use crate::services::printable::{PrintBlock, ZReportFigures};
use crate::services::write_path::types::CanonicalFiscalCommand;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const SCHEMA_VERSION: &str = "1.0";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
// bd PRRO_GATE-arx — the adapter-authored REQUEST surface is strict, matching the signer
// structs (`stage_sign.rs`): a typo'd field from an integrator must be a loud 400
// (`MALFORMED_JSON`, detail server-side-logged), never a receipt silently issued WITHOUT
// the field — the gateway cannot tell "not sent" from "sent, spelled wrong, dropped".
// Every nested request struct below carries the same attribute; the RESPONSE structs stay
// tolerant (we author those, and driver mirrors ignore additive fields by design).
#[serde(deny_unknown_fields)]
pub struct CanonicalCommand {
    pub schema_version: String,
    pub fiscal_number: String,
    pub command_type: CommandType,
    pub idempotency_key: String,
    pub cashier_id: Option<String>,
    pub department: Option<String>,
    pub return_check_number: Option<String>,
    pub payload: ReceiptPayload,
}

/// Success response envelope (`ok == true`).  Failures use
/// [`CanonicalErrorResponse`].
///
/// **Consumer compatibility (piece-4a ACCEPT scope):**
///  - **WebCheck shim** — the *pilot* ingress consumer; FULL compatibility
///    (reads every field, incl. `report_xml`; the additive `issued_offline`
///    is ignored by a reader that does not know it).  piece-4a's response contract is ACCEPTed
///    against THIS route.
///  - **`maria304_driver`** — PARTIAL, and NOT a live `prro` consumer yet
///    (built against the Python gateway; re-pointing at `prro` is separate
///    wiring — see plan §0).  Its mirror ignores unknown fields (no
///    `deny_unknown_fields`), so the additive `request_id`/`schema_version`/
///    `report_xml` are wire-safe for it.  BUT its `fiscal_id` is a required
///    `String`, so an **`OFFLINE_LOCAL_ACK` response with `fiscal_id: null`
///    would FAIL its JSON decode** (`BridgeError::Transport`), not merely
///    mis-classify.  Updating the driver mirror to `Option` + an
///    `OFFLINE_LOCAL_ACK` outcome is a **tracked obligation, prerequisite
///    to re-pointing maria304 at `prro`** (plan §0 carry-forward) — out of
///    RS-2 scope.
///
/// RS-2 piece-4 additions: `request_id` + `schema_version` (#7 — outbound
/// canonical envelope) + optional Q4 `report_xml` (consumed by the
/// WebCheck shim → `StatusBarXML` for `ReportZ`; `maria304_driver` has no
/// field for it and ignores it).  Response *shapes* are round-trip-guarded
/// by this file's `response_tests` (the `ingress_dto_parity.rs` fixtures
/// cover the **request** DTO only).
///
/// **The receipt's identity depends on how it was issued** (one rule,
/// [`receipt_identity`], for the first answer and every replay):
///  - **online** — `fiscal_id` = the tax service's fiscal number
///    (`server_fiscal_no`), `fiscal_ts` = when the tax service confirmed it
///    (`first_kvt1_at`), `issued_offline = false`;
///  - **offline** — `fiscal_id` = the receipt's OFFLINE fiscal number (the code
///    the tax service issued in advance, `offline_dps_code` — the number the
///    receipt is printed with), `fiscal_ts` = the receipt's own business time
///    (`business_ts`: nothing is confirmed yet), `issued_offline = true`.  The
///    three stay the same after the drain (`document_state` becomes `ACK`),
///    so a replay a day later says what the first answer said.
///
/// `fiscal_id` / `fiscal_ts` stay `Option`: `null` (never an empty string,
/// which the driver's `classify_response` would treat as a data-contract
/// violation / SoftBlock) only when no number is known.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CanonicalResponse {
    pub ok: bool,
    /// Server-minted request id as **lowercase 32-char hex** (see
    /// [`request_id_to_string`]) echoed for correlation.
    pub request_id: String,
    pub schema_version: String,
    pub document_id: String,
    /// The receipt's fiscal number: online — the tax service's
    /// (`server_fiscal_no`); offline — its offline fiscal number
    /// (`offline_dps_code`).  See the struct doc.
    pub fiscal_id: Option<String>,
    /// Online — when the tax service confirmed the receipt (`null` until it
    /// has); offline — the receipt's own business time.  Either way
    /// `YYYY-MM-DD HH:MM:SS`, UTC ([`receipt_identity`]).  See the struct doc.
    pub fiscal_ts: Option<String>,
    /// `true` when the receipt was issued OFFLINE — then `fiscal_id` is its
    /// offline fiscal number and `fiscal_ts` its business time.  Additive:
    /// `false` for an online receipt, and for an answer without the field.
    #[serde(default)]
    pub issued_offline: bool,
    pub document_state: String,
    #[serde(default)]
    pub sale_total_kopecks: u64,
    #[serde(default)]
    pub return_total_kopecks: u64,
    /// The change given on a SALE paid above its total (from its cash leg — the
    /// gateway derives it, `convert.rs`).  Omitted when there is none, so every other
    /// answer is byte-identical to what it was before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_kopecks: Option<u64>,
    /// The cash rounding of the receipt as the caller stated it (plus — up, minus — down).
    /// Omitted, with [`to_pay_kopecks`](Self::to_pay_kopecks), when the receipt is not rounded:
    /// every other answer is byte-identical to what it was before the fields existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_rounding_kopecks: Option<i64>,
    /// What a rounded receipt is settled for: its goods total plus the rounding (on a return —
    /// what is paid back). `sale_total_kopecks` / `return_total_kopecks` stay the goods total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_pay_kopecks: Option<u64>,
    /// Q4 — raw Z-report XML for the WebCheck shim's `ReportZ`
    /// (passthrough from RS-3); omitted for every non-Z response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_xml: Option<String>,
}

/// L6 — X-report (поточний звіт) response body: a local-only, SIDE-EFFECT-FREE
/// snapshot of the current open shift's turnover.
///
/// It is NOT a fiscal document: it is never sent to DPS, consumes no fiscal
/// number, advances no chain, writes no row.  It mirrors the Z-report turnover
/// (`aggregate_z_payload` — payforms / `<IO>` service-io / `<EPZ>` / `<TXS>` tax
/// / `<NC>` counts) MINUS the chain fields a Z carries (`local_number` /
/// z-number / MAC — those are stamped at SIGN time, which an X-report never
/// reaches), PLUS the running cash-on-hand (the drawer balance a mid-shift check
/// exists to show).
///
/// `turnover` is the parsed aggregated payload from
/// [`convert::aggregate_z_payload`](crate::runtime::ingress::convert::aggregate_z_payload)
/// — reused verbatim (SSOT), NOT re-implemented.  It is a JSON object with
/// `payments` / `service_sums` / `epz` / `tax_summaries` / `sell_count` /
/// `return_count`.  Serialised inline so the WebCheck shim / operator UI reads
/// one flat body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct XReportPayload {
    /// Always `true` — an X-report response is a success (the read succeeded).
    pub ok: bool,
    pub request_id: String,
    pub schema_version: String,
    pub fiscal_number: String,
    /// The aggregated shift turnover (payforms / service-io / EPZ / tax /
    /// counts).  Reused from `aggregate_z_payload` — the SSOT.
    pub turnover: serde_json::Value,
    /// Running cash-on-hand for the open shift (kopecks) — the drawer balance.
    pub cash_on_hand_kop: i64,
}

/// Receipt printing, slice A — an answer of `POST /v1/ingress/:source?print=1`: the answer's
/// own fields, unchanged and in their order, then `print` and — only when the block could not
/// be built — `print_error`. An answer to a request WITHOUT `print=1` is never wrapped: it is
/// serialised exactly as before (`runtime/ingress/server.rs`).
#[derive(Serialize)]
pub struct WithPrint<'a, T: Serialize> {
    #[serde(flatten)]
    pub answer: &'a T,
    /// `None` → no field: the answer has no printable form. `Some(Some(block))` → the block.
    /// `Some(None)` → `"print": null`: it could not be built, see `print_error`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub print: Option<Option<PrintBlock>>,
    /// The builder's stable code when `print` is `null`; no field otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub print_error: Option<String>,
}

/// Receipt printing, slice A — the answer of the read-only reprint route `GET /v1/print/:fn`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PrintResponse {
    /// Always `true`.
    pub ok: bool,
    pub schema_version: String,
    pub print: PrintBlock,
    /// Only when the document printed is a Z report: its figures in machine-readable form
    /// (`printable::z_report_figures`). No field otherwise — additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z_report: Option<ZReportFigures>,
}

/// The receipt's identity as every answer states it — `(fiscal_id, fiscal_ts,
/// issued_offline)` of [`CanonicalResponse`]: the tax service's number and
/// confirmation time for a receipt issued online; its offline fiscal number and
/// business time for one issued offline (whatever the tax service has assigned
/// since).  ONE rule for the first answer (`handler::build_success`) and every
/// replay (`replay::build_accepted`).
pub fn receipt_identity(
    dps_fiscal_id: Option<String>,
    dps_confirmed_at: Option<String>,
    offline: Option<&OfflineIssue>,
) -> (Option<String>, Option<String>, bool) {
    match offline {
        Some(o) => (
            o.fiscal_no.clone(),
            o.issued_at.as_deref().map(answer_ts),
            true,
        ),
        None => (dps_fiscal_id, dps_confirmed_at, false),
    }
}

/// `fiscal_ts` has ONE shape in every answer: `YYYY-MM-DD HH:MM:SS`, UTC, whole seconds — the
/// shape the tax service's confirmation time of an online receipt is stored in (`first_kvt1_at`,
/// SQLite `CURRENT_TIMESTAMP`). An offline receipt's business time is stored as RFC 3339
/// (`business_ts`, `2026-12-15T17:45:16.433767600+00:00`); the answer shows it in that same shape
/// (`2026-12-15 17:45:16`). Presentation only: the stored value is not touched. A value that is
/// not RFC 3339 is shown as stored.
fn answer_ts(stored: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(stored) {
        Ok(at) => at
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        Err(_) => stored.to_string(),
    }
}

/// Format an internal `request_id` (`[u8; 16]`, uuid-v7 bytes) as the
/// canonical wire/log string: **lowercase 32-char hex, no separators**.
/// Pinned here (piece-4a) so the piece-5 handler + every other surface
/// render the id identically (no hyphenated-UUID vs hex drift).
pub fn request_id_to_string(request_id: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in request_id {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Typed error envelope.  The driver decodes `{ok:false, error_code,
/// error_message}` when the success [`CanonicalResponse`] decode fails
/// (`maria304_driver::bridge::http_client`), so those three fields are
/// the load-bearing contract; `request_id`/`schema_version` echo the
/// request for correlation.  A pre-RS-3 `NotImplemented`, a convert
/// rejection, an inbox `Conflict`, etc. all render as this — **never** a
/// success `CanonicalResponse` with empty fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CanonicalErrorResponse {
    /// Always `false`.
    pub ok: bool,
    pub request_id: String,
    pub schema_version: String,
    /// Stable machine code (e.g. `PAYLOAD_SCHEMA`, `FN_MISMATCH`,
    /// `NOT_IMPLEMENTED`, `IDEMPOTENCY_CONFLICT`).
    ///
    /// CONSUMER NOTE — two values are not terminal, both HTTP 202: the receipt
    /// is NOT rejected.
    ///   - `"IN_PROGRESS"`: still being fiscalized (a replay of an in-flight
    ///     key).  A blocking client (the WebCheck COM shim) MUST re-poll
    ///     (`GET /v1/request/:fn?key=…` or a bounded re-POST) rather than
    ///     surface it to the cashier as a failure.
    ///   - `"AWAITS_OPERATOR_RULING"`: the document waits for a person
    ///     (`document_id`, and `server_fiscal_no` when it has one).  Polling
    ///     does not settle it: show `error_message` to the cashier and do NOT
    ///     ring the receipt again; the same request asked later is answered
    ///     with what the person decided.
    ///
    /// Every OTHER `error_code` here is terminal for this submission.
    pub error_code: String,
    pub error_message: String,
    /// MED-2 — `true` when an idempotency `Conflict` stems from an
    /// operator payment-slot **rename** (config drift), so the client /
    /// audit treats it as config drift, NOT tampering.  Default `false`.
    #[serde(default)]
    pub config_drift: bool,
    /// `CASHIER_SHIFT_OPEN_ELSEWHERE` only: the register on which the cashier's shift is
    /// still open, as the tax service named it.  Absent from the JSON otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_fiscal_number: Option<String>,
    /// The gateway's id of the document a person has to settle: `AWAITS_OPERATOR_RULING` — the
    /// request's own; `Z_QUIESCENCE_PENDING` — the (first) one the Z report waits for, when it
    /// waits for a person.  Absent from the JSON otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
    /// The tax service's number of `document_id`'s document, when it has one.  Not
    /// `fiscal_id`: a success answer's field, and this answer is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_fiscal_no: Option<String>,
}

/// `GET /v1/request/:fn` — `404 REQUEST_NOT_FOUND`: the error envelope, then the key as the
/// gateway read it from the query, so that a caller that encoded it wrongly sees the difference.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequestNotFound {
    #[serde(flatten)]
    pub answer: CanonicalErrorResponse,
    pub key: String,
}

/// RS-2 piece-6 — read-only status envelope for `GET /v1/status/:fn` (the
/// WebCheck shim's Initialization / GetCurrentStatus).  An outbound canonical
/// envelope, so it carries `schema_version` (#7).  A pure projection of
/// `node_state` + the last server `ACK` + the active offline session — ZERO
/// write-path side effects.
///
/// **Wire enum contract** (the consumer branches on these exact strings; a
/// rename is a breaking wire change — guarded exhaustively by
/// `status_wire_enum_contract` below):
///   - `node_mode` ∈ `ONLINE` | `GOING_OFFLINE` | `OFFLINE` | `GOING_ONLINE`
///     | `BLOCKED` | `STOP_MODE` | `CRYPTO_DEGRADED`.
///   - `shift_state` ∈ `CREATED` | `OPENING` | `OPENED_LOCAL_PENDING_DRAIN`
///     | `OPENED` | `CLOSING_LOCAL_PENDING_DRAIN` | `CLOSING` | `CLOSED`
///     | `REQUIRES_MANUAL_RECONCILIATION` | `ERROR`.
///   - `offline_session.state` ∈ `OPEN` | `DRAINING` (only the active set is
///     ever surfaced).
///
/// **Null policy:** every optional field serializes as explicit `null`, NEVER
/// omitted — the GetCurrentStatus consumer switches on field presence, so do
/// NOT add `#[serde(skip_serializing_if)]` here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatusResponse {
    pub schema_version: String,
    pub fiscal_number: String,
    /// The register's configured fiscal mode (`fiscal_number_config.fiscal_mode`): `test` — it
    /// works against the tax service's test server — or `prod`. A client that must never touch
    /// a production register (the parallel-run mirrors) checks it before its first command and
    /// treats anything but `test`, `null` included, as a refusal. `null` only when the register
    /// has no configuration row. Additive, read-only.
    pub fiscal_mode: Option<String>,
    /// `node_state.mode` ([`NodeMode`](crate::db::models::enums::NodeMode)).
    pub node_mode: String,
    /// `node_state.shift_state` ([`ShiftState`](crate::db::models::enums::ShiftState)).
    pub shift_state: String,
    /// The open shift's id (lowercase-32-hex); `null` when no shift is open.
    pub current_shift_id: Option<String>,
    /// Next local document number (`node_state.next_lnd`).
    pub next_local_number: i64,
    /// Next Z-report number (`node_state.next_z_report_number`).
    pub next_z_report_number: i64,
    /// The FN's most recent REAL DPS fiscal number — a terminal `ACK` with a
    /// non-empty `server_fiscal_no` (INCLUDING an offline-drained doc once DPS
    /// confirms it; the `ACK` filter is terminal-state, not `fs_mode`); `null`
    /// if none yet.  An `OFFLINE_LOCAL_ACK` is NOT a candidate (no DPS number).
    pub last_server_fiscal_no: Option<String>,
    /// The active offline session (`OPEN` / `DRAINING`), or `null` when online.
    pub offline_session: Option<OfflineSessionInfo>,
    /// Pilot P0 — when the FN's signing key expires (RFC 3339, UTC); `null` when the
    /// gateway holds no key for the FN (no operator registered, or the key failed to
    /// load). Additive field.
    pub key_valid_to: Option<String>,
    /// Pilot P0 — `true` when the key expires in less than 15 days (WebCheck prints the
    /// same warning on receipts). A shift cannot be OPENED once fewer than 36 hours
    /// remain (`OPERATOR_KEY_EXPIRING`). Additive field.
    pub key_expiry_warning: bool,
    /// Documents issued offline that the tax service has not confirmed yet. Additive.
    pub offline_backlog: i64,
    /// Documents held for manual reconciliation that nobody ruled on yet — each waits for a
    /// person. Additive.
    pub manual_reconciliation: i64,
    /// Documents a person ruled "not accepted": settled, waiting for nobody, never in
    /// `attention`. Additive; OMITTED when 0 and read as 0 when absent, as
    /// [`Self::detached_shifts`].
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ruled_out_documents: i64,
    /// Unused offline codes. Additive.
    pub offline_codes_free: i64,
    /// Seconds of offline work this calendar month, and the legal limit. Additive.
    pub offline_month_seconds_used: i64,
    pub offline_month_seconds_limit: i64,
    /// Why the register needs a person — stable codes
    /// (`services::register_health::attention`); EMPTY when it does not. Working offline
    /// is not a reason. `WAITS_TAX_SERVICE` alone needs no person: the register is stopped until
    /// the tax service answers. A monitoring script needs only `attention != []`. Additive.
    pub attention: Vec<String>,
    /// A restart of the gateway that is waiting for its moment (a new version of the program
    /// downloaded and waiting to be installed), as the serving process publishes it through the
    /// listener front ([`super::fronts::StatusNotes`]); `null` when none waits (and on a listener
    /// served without a front). Additive, read-only.
    pub pending_restart: Option<PendingRestart>,
    /// How many DETACHED shifts the register holds — shifts closed offline whose Z the tax
    /// service has not received yet, after which the next shift was opened (design "a new shift
    /// during a long outage"; `shifts::detached_for_fn`). Additive, and with
    /// [`Self::ruled_out_documents`] the exception to the null policy above: OMITTED when 0, so
    /// the answer for a register without one is byte-for-byte what it was before the field
    /// existed; read as 0 when absent.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub detached_shifts: i64,
}

/// `skip_serializing_if` of [`StatusResponse::detached_shifts`] and
/// [`StatusResponse::ruled_out_documents`].
fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// A restart that waits for its moment ([`StatusResponse::pending_restart`]). General: what
/// the restart is for is the publisher's word (`reason`), the core gives only the place.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingRestart {
    /// What the restart is for: `update` — a new version of the program.
    pub reason: String,
    /// The version that waits, when the restart brings one.
    pub version: Option<String>,
    /// Since when it waits (RFC 3339, UTC).
    pub since: String,
    /// What it waits for: `shift_open` (a shift is open on a register), `document_in_progress`
    /// (a document is on its way), `operator` (it is installed only on the operator's request).
    pub waits_for: String,
}

/// The active offline session indicator on [`StatusResponse`].  Read-only
/// id + state; the remaining-code COUNT is intentionally NOT here (a separate
/// follow-up — its semantics, code-state set, and HB5 correlation need
/// pinning).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OfflineSessionInfo {
    /// Offline session id (lowercase-32-hex).
    pub id: String,
    /// `offline_sessions.state` (`OPEN` / `DRAINING`).
    pub state: String,
    /// The tax service's code of its refusal to close the session — beside the attention reason
    /// `OFFLINE_SESSION_END_REFUSED`. Additive, and an exception to the null policy as
    /// [`StatusResponse::detached_shifts`]: OMITTED when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_refused_code: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CommandType {
    Sell,
    Return,
    ShiftOpen,
    ShiftClose,
    XReport,
    ZReport,
    ServiceIn,
    ServiceOut,
    CashWithdrawal,
    /// EPZ — видача готівки за ЕПЗ (cash advance against a card).  Maps to
    /// `DocType::CashAdvanceEpz` (distinct from the fail-closed
    /// `CashWithdrawal` placeholder).
    CashAdvanceEpz,
    PeriodicReport,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReceiptDirection {
    #[default]
    Sale,
    Return,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct ReceiptPayload {
    #[serde(default)]
    pub direction: ReceiptDirection,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub goods: Vec<FiscalLine>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub payments: Vec<CanonicalPayment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dual_tax_mode: Option<DualTaxMode>,
    pub totals: Totals,
    /// A discount / markup on the WHOLE receipt (SELL / RETURN).  It never reaches the
    /// wire as such: the converter spreads it over the lines in proportion to what each
    /// line is charged, so every line carries its share as its own discount — the shape
    /// the reference register software sends (there the point of sale does the spreading).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount: Option<Discount>,
    /// The cash rounding of the receipt (SELL / RETURN), kopecks: plus — up, minus — down.
    /// `totals` stays the goods' total BEFORE rounding; what is owed is that total plus this.
    /// Absent and `0` are the same receipt. The caller rounds: the gateway checks the bounds
    /// (`CASH_ROUNDING_…`) and does not enforce the National Bank's table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_rounding_kopecks: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_frames: Vec<RawFrame>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RawFrame {
    pub opcode: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct FiscalLine {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uktzed: Option<String>,
    pub quantity_milli: u64,
    pub price_kopecks: u64,
    pub tax_group_1: u8,
    pub tax_group_2: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub article_code: Option<ArticleCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discount: Option<Discount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excise_stamps: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
}

/// The product code of a line: a JSON number (what the first clients send) or a JSON string.
/// It is written back as it came — never turned from one into the other — and reaches the
/// receipt (`<P C="…">`) as its text. What a text code may be: `convert::article_code_text`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ArticleCode {
    Number(u64),
    Text(String),
}

impl ArticleCode {
    /// The code a stored receipt carries, as a request would state it: a number when the text is
    /// exactly that number (`"101"`), the text itself otherwise (`"007"`, `"A-12"`).
    pub fn of_stored(code: &str) -> Self {
        match code.parse::<u64>() {
            Ok(n) if n.to_string() == code => Self::Number(n),
            _ => Self::Text(code.to_string()),
        }
    }
}

impl From<u64> for ArticleCode {
    fn from(n: u64) -> Self {
        Self::Number(n)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Discount {
    pub direction: DiscountDirection,
    pub name: String,
    pub amount_kopecks: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DiscountDirection {
    Discount,
    Markup,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CanonicalPayment {
    #[serde(rename = "type")]
    pub kind: PaymentKind,
    pub amount_kopecks: u64,
    /// The number of the register's payment form this payment is made with.  Required for
    /// `"type": "FORM"` — the way to name a form beyond the four every register has.  For
    /// the four named types it may be omitted; if given it must be that type's own number
    /// (CASH 1, CASHLESS_1..3 = 2..4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_index: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acquirer_slip: Option<AcquirerSlip>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum PaymentKind {
    #[serde(rename = "CASH")]
    Cash,
    #[serde(rename = "CASHLESS_1")]
    Cashless1,
    #[serde(rename = "CASHLESS_2")]
    Cashless2,
    #[serde(rename = "CASHLESS_3")]
    Cashless3,
    /// Any payment form of the register, named by its number (`form_index`).  A register
    /// always has forms 1..4; more are added as needed (`prro admin add-payment`).
    #[serde(rename = "FORM")]
    Form,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AcquirerSlip {
    pub payment_form_index: u8,
    pub merchant_id: String,
    pub terminal_id: String,
    pub operation_type: String,
    pub pan: String,
    pub approval_code: String,
    pub payment_system: String,
    pub transaction_code: String,
    pub fee_kopecks: u64,
    pub cashier_signature_placeholder: bool,
    pub cardholder_signature_placeholder: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DualTaxMode {
    pub tax_group_1: u8,
    pub tax_group_2: u8,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    pub sale_kopecks: u64,
    pub return_kopecks: u64,
}

#[derive(Debug, Error)]
pub enum MappingError {
    /// W4-Z0 piece 9 — wire `fiscal_number` does NOT match the
    /// listener's configured FN (per `ops/config.yaml`).  Listener
    /// rejects the receipt before any write-path work begins.
    #[error("listener FN mismatch: wire={wire_fn:?} listener={listener_fn:?}")]
    FnConfigMismatch {
        wire_fn: String,
        listener_fn: String,
    },

    #[error("schema_version mismatch: expected {expected}, got {actual}")]
    SchemaVersionMismatch {
        expected: &'static str,
        actual: String,
    },
    #[error("unsupported command_type for fiscal pipeline: {0:?}")]
    UnsupportedCommandType(CommandType),
    #[error("invalid cashier_id: {0}")]
    InvalidCashierId(#[from] CashierIdError),
    #[error("canonical JSON serialisation failed: {0}")]
    CanonicalSerialise(#[from] serde_json::Error),
}

pub fn to_canonical_fiscal_command(
    cmd: &CanonicalCommand,
) -> Result<CanonicalFiscalCommand, MappingError> {
    if cmd.schema_version != SCHEMA_VERSION {
        return Err(MappingError::SchemaVersionMismatch {
            expected: SCHEMA_VERSION,
            actual: cmd.schema_version.clone(),
        });
    }

    let doc_type = match cmd.command_type {
        CommandType::Sell => DocType::Sell,
        CommandType::Return => DocType::Return,
        CommandType::ShiftOpen => DocType::ShiftOpen,
        CommandType::ShiftClose => DocType::ShiftClose,
        CommandType::XReport => DocType::XReport,
        CommandType::ZReport => DocType::ZReport,
        CommandType::ServiceIn => DocType::ServiceIn,
        CommandType::ServiceOut => DocType::ServiceOut,
        CommandType::CashWithdrawal => DocType::CashWithdrawal,
        CommandType::CashAdvanceEpz => DocType::CashAdvanceEpz,
        CommandType::PeriodicReport => {
            return Err(MappingError::UnsupportedCommandType(
                CommandType::PeriodicReport,
            ));
        }
    };

    // total_sum_kop derivation — explicit per variant so the None
    // arms are intentional rather than the residue of a wildcard.
    // Self-review finding #1 (2026-05-26): driver `Totals` struct only
    // carries `sale_kopecks` + `return_kopecks`.  Cash-movement ops
    // (ServiceIn / ServiceOut / CashWithdrawal) are MONETARY per UA
    // fiscal protocol but the driver does not emit their amounts via
    // `Totals` — the source data lives in `raw_frames` and is parsed
    // by M5.  Until then `None` is the truthful answer: we don't
    // know the cash amount at this layer.  `mac_recovery.rs` accepts
    // NULL `total_sum_kop` (column is nullable) — the MAC chain
    // input is `total_sum_kop OR 0` so a NULL doesn't break
    // determinism, only obscures the cash subtotal in reporting
    // queries.  SHIFT_OPEN / SHIFT_CLOSE / reports legitimately have
    // no monetary total.
    let total_sum_kop = match cmd.command_type {
        CommandType::Sell => Some(cmd.payload.totals.sale_kopecks as i64),
        CommandType::Return => Some(cmd.payload.totals.return_kopecks as i64),
        CommandType::ServiceIn | CommandType::ServiceOut | CommandType::CashWithdrawal => None, // M5: parse from raw_frames
        // EPZ carries its cash-out sum in the card payment leg, not `Totals`;
        // the amount is derived in `convert.rs` (like service-io).  None here.
        CommandType::CashAdvanceEpz => None,
        CommandType::ShiftOpen
        | CommandType::ShiftClose
        | CommandType::XReport
        | CommandType::ZReport => None, // no monetary total by design
        CommandType::PeriodicReport => unreachable!(
            "PeriodicReport rejected by command_type match arm above; \
             control flow does not reach total_sum_kop derivation"
        ),
    };

    // business_ts at mapping time.  Wall-clock (`Utc::now()`) here
    // means a retried `to_canonical_fiscal_command` call for the same
    // logical fiscal event produces a DIFFERENT business_ts on each
    // invocation.  `payload_sha256_canonical` is intentionally stable
    // across retries (it hashes `cmd.payload` only — see below); but
    // the persisted `fiscal_documents.business_ts` row differs between
    // attempts, which the MAC-chain recovery path (`mac_recovery.rs`
    // §business_ts read) treats as a fresh document.  Pre-pilot risk
    // is bounded because `ingress_inbox::insert`'s idempotency_key
    // probe blocks duplicate processing BEFORE business_ts lands.
    // M5 plumbs the driver-supplied business clock through
    // `raw_frames` parsing; this placeholder is the W3-scope contract.
    let business_ts = chrono::Utc::now().to_rfc3339();

    // Hash scope: `cmd.payload` ONLY — NOT the full envelope.  The
    // field name `payload_sha256_canonical` promises payload-scope,
    // and integrity-check semantics require that two retries with the
    // same fiscal goods/payments but different `idempotency_key` /
    // `cashier_id` / `department` produce the SAME hash (so an
    // operator can detect payload tampering independently of routing
    // metadata drift).  Envelope-level uniqueness is the
    // `idempotency_key` field's job, not the hash's.
    let payload_json_bytes = canonical_json_bytes(&cmd.payload)?;
    let payload_json = String::from_utf8(payload_json_bytes.clone())
        .expect("canonical JSON is always valid UTF-8 (serde_json output)");
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(&payload_json_bytes).into();

    // `cashier_id` mapping — explicit empty-vs-absent distinction.
    // Self-review finding #3 (Round 2 audit, 2026-05-26):
    //
    //   `cashier_id: None`        → `signed_by_cashier_id = None`
    //                                (operator intentionally omitted
    //                                cashier id from envelope).
    //   `cashier_id: Some(s)` where `s` non-empty
    //                              → `Some(CashierId::new(s)?)`.
    //   `cashier_id: Some("")`    → typed `InvalidCashierId(
    //                                CashierIdError::Empty)` —
    //                                empty string is MALFORMED input,
    //                                NOT semantic-absent.  Previously
    //                                `.filter(|s| !s.is_empty())`
    //                                normalised it to `None` which
    //                                (a) hid wire-bug from operator
    //                                audit_log and (b) shifted the
    //                                failure surface to the signer
    //                                (where the precise context is
    //                                gone).  Drop the filter.
    let signed_by_cashier_id = cmd.cashier_id.as_deref().map(CashierId::new).transpose()?;

    Ok(CanonicalFiscalCommand {
        doc_type,
        business_ts,
        total_sum_kop,
        payload_json,
        payload_sha256_canonical,
        // RS-3 D5: non-Z DTO conversion — source and canonical hashes coincide
        // (one payload). The A1Z Z path is the only place they diverge.
        source_sha256: payload_sha256_canonical,
        signed_by_cashier_id,
        driver_id: None, // W4-Z0 piece 9: set via `to_canonical_fiscal_command_with_context`
    })
}

/// W4-Z0 piece 9 — listener-stamped variant.  Validates wire
/// `fiscal_number` matches the listener's configured FN, then maps
/// + stamps the driver_id into the canonical command.  Listener
///   catches the cross-FN typo at the source instead of letting the
///   boot-time reconcile audit catch it hours later.
pub fn to_canonical_fiscal_command_with_context(
    cmd: &CanonicalCommand,
    listener_driver_id: crate::db::models::ids::DriverId,
    listener_fn: &str,
) -> Result<CanonicalFiscalCommand, MappingError> {
    if cmd.fiscal_number != listener_fn {
        return Err(MappingError::FnConfigMismatch {
            wire_fn: cmd.fiscal_number.clone(),
            listener_fn: listener_fn.to_string(),
        });
    }
    let mut canonical = to_canonical_fiscal_command(cmd)?;
    canonical.driver_id = Some(listener_driver_id);
    Ok(canonical)
}

pub fn canonical_json_bytes<T: Serialize>(v: &T) -> Result<Vec<u8>, serde_json::Error> {
    fn sort_recursive(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                let original = std::mem::take(map);
                let mut sorted: std::collections::BTreeMap<String, serde_json::Value> =
                    std::collections::BTreeMap::new();
                for (k, mut child) in original {
                    sort_recursive(&mut child);
                    sorted.insert(k, child);
                }
                *map = serde_json::Map::from_iter(sorted);
            }
            serde_json::Value::Array(arr) => {
                for item in arr {
                    sort_recursive(item);
                }
            }
            _ => {}
        }
    }
    let mut value = serde_json::to_value(v)?;
    sort_recursive(&mut value);
    serde_json::to_vec(&value)
}

#[cfg(test)]
mod response_tests {
    use super::*;

    /// Success response: driver-decodable shape, the piece-4 additions
    /// (request_id / schema_version) present, report_xml omitted when None.
    #[test]
    fn success_response_shape_and_omits_report_xml_when_none() {
        let r = CanonicalResponse {
            ok: true,
            request_id: "req-1".to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            document_id: "doc-1".to_string(),
            fiscal_id: Some("12345".to_string()),
            fiscal_ts: Some("2026-06-06T00:00:00Z".to_string()),
            issued_offline: false,
            document_state: "ACK".to_string(),
            sale_total_kopecks: 15000,
            return_total_kopecks: 0,
            change_kopecks: None,
            cash_rounding_kopecks: None,
            to_pay_kopecks: None,
            report_xml: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""ok":true"#));
        assert!(json.contains(r#""document_id":"doc-1""#));
        assert!(json.contains(r#""fiscal_id":"12345""#));
        assert!(json.contains(r#""request_id":"req-1""#));
        assert!(json.contains(r#""schema_version":"1.0""#));
        assert!(
            !json.contains("report_xml"),
            "report_xml must be omitted when None: {json}"
        );
        let back: CanonicalResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r);
    }

    /// Offline-local-ack: no DPS fiscal id yet → `fiscal_id`/`fiscal_ts`
    /// serialise `null` (NOT an empty string that the driver would treat
    /// as SoftBlock), with `document_state = "OFFLINE_LOCAL_ACK"`.
    #[test]
    fn offline_local_ack_response_has_null_fiscal_id_not_empty() {
        let r = CanonicalResponse {
            ok: true,
            request_id: "req-off".to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            document_id: "doc-off".to_string(),
            fiscal_id: None,
            fiscal_ts: None,
            issued_offline: true,
            document_state: "OFFLINE_LOCAL_ACK".to_string(),
            sale_total_kopecks: 15000,
            return_total_kopecks: 0,
            change_kopecks: None,
            cash_rounding_kopecks: None,
            to_pay_kopecks: None,
            report_xml: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""fiscal_id":null"#), "{json}");
        assert!(json.contains(r#""fiscal_ts":null"#));
        assert!(json.contains(r#""document_state":"OFFLINE_LOCAL_ACK""#));
        assert!(
            !json.contains(r#""fiscal_id":"""#),
            "must NOT be empty-string"
        );
        let back: CanonicalResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r);
    }

    /// bd PRRO_GATE-bum — one rule for the identity of a receipt: online → the tax service's
    /// number and confirmation time; offline → the offline fiscal number and the business
    /// time, even once the tax service has an id of its own for it (after the drain).
    #[test]
    fn receipt_identity_online_is_the_tax_service_s_offline_is_the_offline_number() {
        let dps = || {
            (
                Some("DPS-1".to_string()),
                Some("2026-12-12T10:00:05Z".to_string()),
            )
        };
        let (id, ts) = dps();
        assert_eq!(
            receipt_identity(id, ts, None),
            (
                Some("DPS-1".to_string()),
                Some("2026-12-12T10:00:05Z".to_string()),
                false
            )
        );
        let offline = OfflineIssue {
            fiscal_no: Some("eYme-jhnkWQ".to_string()),
            issued_at: Some("2026-12-12T09:00:00+00:00".to_string()),
        };
        let (id, ts) = dps();
        assert_eq!(
            receipt_identity(id, ts, Some(&offline)),
            (
                Some("eYme-jhnkWQ".to_string()),
                Some("2026-12-12 09:00:00".to_string()),
                true
            )
        );
    }

    /// Rehearsal 2026-12-15 — one field, one shape: an offline receipt's `fiscal_ts` (its
    /// business time, stored RFC 3339 with a fraction) is answered `YYYY-MM-DD HH:MM:SS` in UTC,
    /// the shape of the online one (`first_kvt1_at`, as SQLite stores it), which passes as it is.
    #[test]
    fn offline_fiscal_ts_is_answered_in_the_shape_of_the_online_one() {
        let offline_at = |issued_at: &str| {
            receipt_identity(
                None,
                None,
                Some(&OfflineIssue {
                    fiscal_no: Some("code".to_string()),
                    issued_at: Some(issued_at.to_string()),
                }),
            )
            .1
        };
        // The two answers seen live, minutes apart, same register.
        assert_eq!(
            offline_at("2026-12-15T17:45:16.433767600+00:00").as_deref(),
            Some("2026-12-15 17:45:16")
        );
        assert_eq!(
            receipt_identity(None, Some("2026-12-15 17:45:11".to_string()), None).1,
            Some("2026-12-15 17:45:11".to_string()),
            "the online one is answered as stored"
        );
        // Truncated, never rounded up (as `CURRENT_TIMESTAMP` is); an offset is taken to UTC.
        assert_eq!(
            offline_at("2026-12-15T17:45:16.999999999Z").as_deref(),
            Some("2026-12-15 17:45:16")
        );
        assert_eq!(
            offline_at("2026-12-15T19:45:16+02:00").as_deref(),
            Some("2026-12-15 17:45:16")
        );
        // Not RFC 3339: shown as stored, never lost.
        assert_eq!(
            offline_at("2026-12-15 17:45:16").as_deref(),
            Some("2026-12-15 17:45:16")
        );
        assert_eq!(offline_at("whatever").as_deref(), Some("whatever"));
        // No business time: still null.
        assert_eq!(
            receipt_identity(
                None,
                None,
                Some(&OfflineIssue {
                    fiscal_no: None,
                    issued_at: None
                })
            )
            .1,
            None
        );
    }

    /// The marker is always on the wire (`false` online) and an older answer without it
    /// reads as `false`.
    #[test]
    fn issued_offline_is_serialised_and_defaults_to_false() {
        let r = CanonicalResponse {
            ok: true,
            request_id: "r".to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            document_id: "d".to_string(),
            fiscal_id: Some("code-1".to_string()),
            fiscal_ts: Some("2026-12-12T09:00:00+00:00".to_string()),
            issued_offline: true,
            document_state: "OFFLINE_LOCAL_ACK".to_string(),
            sale_total_kopecks: 100,
            return_total_kopecks: 0,
            change_kopecks: None,
            cash_rounding_kopecks: None,
            to_pay_kopecks: None,
            report_xml: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""fiscal_id":"code-1""#), "{json}");
        assert!(json.contains(r#""issued_offline":true"#), "{json}");
        let online = serde_json::to_string(&CanonicalResponse {
            issued_offline: false,
            ..r
        })
        .unwrap();
        assert!(online.contains(r#""issued_offline":false"#), "{online}");
        let old: CanonicalResponse = serde_json::from_str(
            r#"{"ok":true,"request_id":"r","schema_version":"1.0","document_id":"d",
                "fiscal_id":"F","fiscal_ts":null,"document_state":"ACK"}"#,
        )
        .unwrap();
        assert!(!old.issued_offline);
    }

    #[test]
    fn request_id_to_string_is_lowercase_32_char_hex() {
        let id = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        let s = request_id_to_string(&id);
        assert_eq!(s, "0123456789abcdeffedcba9876543210");
        assert_eq!(s.len(), 32);
        assert!(s
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    /// Q4: report_xml is carried when present (WebCheck ReportZ).
    #[test]
    fn success_response_includes_report_xml_when_present() {
        let r = CanonicalResponse {
            ok: true,
            request_id: "r".to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            document_id: "d".to_string(),
            fiscal_id: Some("f".to_string()),
            fiscal_ts: Some("t".to_string()),
            issued_offline: false,
            document_state: "ACK".to_string(),
            sale_total_kopecks: 0,
            return_total_kopecks: 0,
            change_kopecks: None,
            cash_rounding_kopecks: None,
            to_pay_kopecks: None,
            report_xml: Some("<ZREP/>".to_string()),
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""report_xml":"<ZREP/>""#), "{json}");
    }

    /// Error envelope: the load-bearing `{ok:false, error_code,
    /// error_message}` shape the driver falls back to.
    #[test]
    fn error_response_is_driver_decodable() {
        let e = CanonicalErrorResponse {
            ok: false,
            request_id: "req-2".to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            error_code: "NOT_IMPLEMENTED".to_string(),
            error_message: "write-path not yet implemented".to_string(),
            config_drift: false,
            other_fiscal_number: None,
            document_id: None,
            server_fiscal_no: None,
        };
        let json = serde_json::to_string(&e).unwrap();
        for absent in ["other_fiscal_number", "document_id", "server_fiscal_no"] {
            assert!(!json.contains(absent), "{absent} absent when None: {json}");
        }
        assert!(json.contains(r#""ok":false"#));
        assert!(json.contains(r#""error_code":"NOT_IMPLEMENTED""#));
        assert!(json.contains(r#""error_message":"#));
        let back: CanonicalErrorResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e);
    }

    /// MED-2: a config-drift Conflict carries the distinguishing flag.
    #[test]
    fn conflict_error_carries_config_drift_flag() {
        let e = CanonicalErrorResponse {
            ok: false,
            request_id: "r".to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            error_code: "IDEMPOTENCY_CONFLICT".to_string(),
            error_message: "payload hash differs".to_string(),
            config_drift: true,
            other_fiscal_number: None,
            document_id: None,
            server_fiscal_no: None,
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(
            json.contains(r#""config_drift":true"#),
            "MED-2 config-drift label must serialize: {json}"
        );
    }

    /// piece-6 review-r3 (Low): the `StatusResponse` wire enum contract —
    /// `node_mode` / `shift_state` / `offline_session.state` strings the
    /// WebCheck shim branches on.  EXHAUSTIVE: a NEW `NodeMode`/`ShiftState`
    /// variant breaks the match below (compile error → forces a wire-contract
    /// decision); a renamed `as_str()` string breaks the assert.  Makes the
    /// `StatusResponse` doc's "guarded exhaustively" claim true.
    #[test]
    fn status_wire_enum_contract() {
        use crate::db::models::enums::{NodeMode, OfflineSessionState, ShiftState};

        let node_wire = |m: NodeMode| match m {
            NodeMode::Online => "ONLINE",
            NodeMode::GoingOffline => "GOING_OFFLINE",
            NodeMode::Offline => "OFFLINE",
            NodeMode::GoingOnline => "GOING_ONLINE",
            NodeMode::Blocked => "BLOCKED",
            NodeMode::StopMode => "STOP_MODE",
            NodeMode::CryptoDegraded => "CRYPTO_DEGRADED",
            NodeMode::Deregistered => "DEREGISTERED",
        };
        for m in [
            NodeMode::Online,
            NodeMode::GoingOffline,
            NodeMode::Offline,
            NodeMode::GoingOnline,
            NodeMode::Blocked,
            NodeMode::StopMode,
            NodeMode::CryptoDegraded,
            NodeMode::Deregistered,
        ] {
            assert_eq!(m.as_str(), node_wire(m), "node_mode wire-string drift");
        }

        let shift_wire = |s: ShiftState| match s {
            ShiftState::Created => "CREATED",
            ShiftState::Opening => "OPENING",
            ShiftState::OpenedLocalPendingDrain => "OPENED_LOCAL_PENDING_DRAIN",
            ShiftState::Opened => "OPENED",
            ShiftState::ClosingLocalPendingDrain => "CLOSING_LOCAL_PENDING_DRAIN",
            ShiftState::Closing => "CLOSING",
            ShiftState::Closed => "CLOSED",
            ShiftState::RequiresManualReconciliation => "REQUIRES_MANUAL_RECONCILIATION",
            ShiftState::Error => "ERROR",
        };
        for s in [
            ShiftState::Created,
            ShiftState::Opening,
            ShiftState::OpenedLocalPendingDrain,
            ShiftState::Opened,
            ShiftState::ClosingLocalPendingDrain,
            ShiftState::Closing,
            ShiftState::Closed,
            ShiftState::RequiresManualReconciliation,
            ShiftState::Error,
        ] {
            assert_eq!(s.as_str(), shift_wire(s), "shift_state wire-string drift");
        }

        // Only the active set is ever surfaced by the status endpoint.
        assert_eq!(OfflineSessionState::Open.as_str(), "OPEN");
        assert_eq!(OfflineSessionState::Draining.as_str(), "DRAINING");
    }
}
