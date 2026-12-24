//! The wire contract between a PRRO gateway and the developer's collector — schema version 1.
//!
//! # Transport
//! * `POST {url}/v1/reports` — a [`Report`]; body: gzip (`Content-Encoding: gzip`) of the JSON
//!   (`Content-Type: application/json`). Sent every `[telemetry] interval_seconds` (default
//!   15 min) and soon after a new "our defect" problem; queued on disk while the collector
//!   cannot be reached (bounded; drops counted in [`Process::telemetry_dropped`]).
//! * `POST {url}/v1/pulse` — a [`Pulse`], plain JSON, every `[telemetry] pulse_seconds`
//!   (default 5 min). NOT queued: a missing pulse is the signal that a gateway is down.
//! * Both: `Authorization: Bearer <install secret>` — a random secret the installation makes
//!   once, with its random id ([`Report::install_id`]); the collector trusts on first use
//!   (binds the secret to the id the first time it sees it). The secret is never in a body.
//!   `User-Agent: prro-gateway/<version>`. Redirects are not followed.
//! * Answer: any `2xx` — delivered (the body is not read beyond a small cap and is ignored);
//!   anything else — kept and retried with backoff (reports) or forgotten (pulses). A report
//!   answered with a 4xx other than 408 / 429 three times is set aside on the PC (never sent
//!   again; counted in [`Process::telemetry_set_aside`]) and the next one goes on — the
//!   collector refused THAT report; a 5xx, 408, 429 or no answer keeps it waiting.
//! * The exception: an answer whose body is an [`AdmissionAnswer`] — a new installation without
//!   an enrollment key. Whatever its status, it is NOT a delivery and nothing of the request was
//!   stored: 202 `waiting` — the gateway goes on making reports into its bounded queue, sends
//!   none of them and, once per report interval, posts its [`AdmissionCard`] to the same address
//!   ([`ADMISSION_CARD`]); 200 `admitted` — it sends
//!   its queue; 403 `refused` — it stops and empties the queue. Only a gateway that sends
//!   [`ADMISSION_HEADER`] gets such an answer.
//!
//! # Consent levels ([`Report::consent_level`])
//! Nothing is sent at level 0 (the default). Level 1 — "Статистика та помилки": per register
//! what its receipt header prints — the business's name and tax number (ЄДРПОУ, or a sole
//! proprietor's taxpayer number), the shop's name and address, the register's fiscal number;
//! counts, codes, states (the current shift's opening time and duration included), the
//! problem journal (with the local and fiscal number of a problem's document), process / host
//! figures, crash locations, log call sites. Level 1 NEVER carries receipt content (goods,
//! prices, sums, payments), XML, cashier names or tax ids, the hostname, or free text from the
//! gateway's logs and journals. Level 2 —
//! "Розширена діагностика" (needs level 1) — adds [`Report::cases`] (for PROBLEM documents
//! only, bounded), crash and log messages, companions' error texts and the hostname. No level
//! ever carries private keys, key passwords, key files, PIN hashes, the control-channel key,
//! the install secret, or any credential from the config.
//!
//! Every field marked "level 2" is `null` (or absent, for `cases`) at level 1. Every figure
//! the gateway could not read is `null` — a report never fails over one.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The schema version every envelope carries.
pub const SCHEMA_VERSION: u32 = 1;
/// Where reports go, relative to the collector's base address.
pub const REPORTS_PATH: &str = "/v1/reports";
/// Where pulses go, relative to the collector's base address.
pub const PULSE_PATH: &str = "/v1/pulse";
/// The heartbeat files' schema version ([`Heartbeat`]).
pub const HEARTBEAT_SCHEMA_VERSION: u32 = 1;

/// One report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub schema_version: u32,
    /// 1 or 2.
    pub consent_level: u8,
    /// The installation's random id (32 hex digits), made once on the gateway's PC.
    pub install_id: String,
    /// Grows by one per report of this installation (a gap = a dropped report).
    pub seq: u64,
    /// When the report was made (RFC 3339, UTC); it may have waited in the queue since.
    pub sent_at: String,
    /// The period the counters cover.
    pub period: Period,
    pub gateway: Gateway,
    #[serde(default)]
    pub host: Host,
    #[serde(default)]
    pub process: Process,
    #[serde(default)]
    pub registers: Vec<Register>,
    #[serde(default)]
    pub counters: Counters,
    /// The journal rows new or changed since the previous report.
    #[serde(default)]
    pub problems: Vec<Problem>,
    #[serde(default)]
    pub crashes: Vec<Crash>,
    #[serde(default)]
    pub log_errors: Vec<LogError>,
    #[serde(default)]
    pub companions: Vec<Companion>,
    pub pc_clock: Option<PcClock>,
    /// Level 2 only (absent at level 1): the problem documents in full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cases: Option<Vec<Case>>,
    /// Cases left out of this report by the caps.
    #[serde(default)]
    pub cases_dropped: u64,
    /// "Повідомити про проблему" from the admin page, made since the previous report.
    #[serde(default)]
    pub user_reports: Vec<UserReport>,
}

/// An operator's own report of a problem (admin page "Повідомити про проблему").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserReport {
    pub at: String,
    pub register_ordinal: Option<u32>,
    /// Level 2 only — the operator's words.
    pub text: Option<String>,
}

/// The collector's optional answer body to a report or a pulse (small; read up to a cap;
/// unknown fields ignored). ADVISORY ONLY: the gateway shows it on the admin overview and
/// does nothing else with it — there are no remote commands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Advice {
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub notice: Option<String>,
}

/// The request header carrying `[telemetry] enrollment_key` (a key the collector issued; it
/// accepts a NEW installation at once with one; without one a new installation waits for
/// admission, see [`ADMISSION_HEADER`]). Never in a body.
pub const ENROLLMENT_HEADER: &str = "X-Prro-Enrollment";

/// The request header by which a gateway says it understands an [`AdmissionAnswer`]: on every
/// pulse and report. Without it a new installation without a key is answered 401, as before
/// admission existed (an older gateway would take a 202 for a delivery).
pub const ADMISSION_HEADER: &str = "X-Prro-Admission";
/// [`ADMISSION_HEADER`] on a pulse and on a report sent from the queue.
pub const ADMISSION_ORDINARY: &str = "1";
/// [`ADMISSION_HEADER`] on a CARD send: the body is an [`AdmissionCard`], never a report. The
/// answer is always an [`AdmissionAnswer`] — so a lost `admitted` is asked for again.
pub const ADMISSION_CARD: &str = "card";

/// What a gateway that waits for admission sends instead of its reports: who it is and whose
/// registers it has. Nothing of problems, documents, cashiers. A field that is not here is an
/// error: the collector refuses (400) a card that carries anything else, so a field added here
/// reaches it only after the collector knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionCard {
    pub schema_version: u32,
    /// [`Report::install_id`].
    pub install_id: String,
    /// [`Gateway::version`].
    pub version: String,
    /// [`Pulse::build`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// [`Pulse::target`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub registers: Vec<AdmissionCardRegister>,
}

/// A register on an [`AdmissionCard`]: the same values as the [`Register`] fields of these names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionCardRegister {
    pub fiscal_number: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_name: Option<String>,
}

/// What a report shows of a register that a card would show.
impl From<&Register> for AdmissionCardRegister {
    fn from(r: &Register) -> Self {
        Self {
            fiscal_number: r.fiscal_number.clone(),
            tax_number: r.tax_number.clone(),
            org_name: r.org_name.clone(),
        }
    }
}

/// Where a new installation stands with the collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Admission {
    /// Known to the collector as a card only (status 202): nothing was stored, keep the queue.
    Waiting,
    /// Admitted (status 200): nothing of THIS request was stored — send the queue now, oldest
    /// first, this report included. Only ever the answer to a request that asked for it.
    Admitted,
    /// Refused by a person (status 403): stop sending. Only an enrollment key changes it.
    Refused,
    /// A value a newer collector may send.
    #[serde(other)]
    Unknown,
}

/// The collector's answer that is about admission: `admission` and NOTHING else. A type of its
/// own, so that nothing added to [`Advice`] can reach an installation that is not admitted. An
/// ordinary answer ([`Advice`]) has no `admission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionAnswer {
    pub admission: Admission,
}

/// The bodies both sides must agree on. The answers: the collector's tests assert that it
/// PRODUCES them, the gateway's that it UNDERSTANDS them; the card — the other way round.
pub mod golden {
    /// An [`super::AdmissionCard`]: two registers, the second with a fiscal number only.
    pub const CARD: &str = r#"{"schema_version":1,"install_id":"c4d00000c4d00000c4d00000c4d00000","version":"0.3.0","build":"0.3.0+0123abcd","target":"x86_64-pc-windows-msvc","registers":[{"fiscal_number":"4000000001","tax_number":"12345678","org_name":"ТОВ «Кава»"},{"fiscal_number":"4000000002"}]}"#;
    /// Status 202.
    pub const WAITING: &str = r#"{"admission":"waiting"}"#;
    /// Status 200.
    pub const ADMITTED: &str = r#"{"admission":"admitted"}"#;
    /// Status 403.
    pub const REFUSED: &str = r#"{"admission":"refused"}"#;
    /// Status 200: an admitted installation's ordinary answer, `[advice]` configured.
    pub const ORDINARY: &str = r#"{"latest_version":"9.9.9","notice":"Оновіть шлюз"}"#;
    /// Status 200: a collector from before admission, `[advice]` empty.
    pub const OLD_COLLECTOR: &str = r#"{"latest_version":null,"notice":null}"#;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Period {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gateway {
    /// The release version (`0.1.0`) — what versions are ordered, grouped and "fixed in" by.
    /// (A sender may append `+<git sha>` when its build was given one.)
    pub version: String,
    pub git_sha: Option<String>,
    pub started_at: String,
    pub uptime_s: u64,
    /// The exact build — see [`Pulse::build`]. Absent from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The target triple the program was built for — see [`Pulse::target`]. Absent from
    /// older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// This PC. Every field `null` when it could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Host {
    /// `windows`, `linux`, `macos`, …
    pub os_family: String,
    /// Windows: edition and version; Linux: the distribution's PRETTY_NAME.
    pub os_version: Option<String>,
    /// Windows: the build number; Linux: the kernel release.
    pub os_build: Option<String>,
    pub arch: String,
    pub cpu_model: Option<String>,
    pub logical_cores: Option<u32>,
    pub ram_total_bytes: Option<u64>,
    pub ram_available_bytes: Option<u64>,
    /// The volume holding the gateway's database.
    pub data_volume_total_bytes: Option<u64>,
    pub data_volume_free_bytes: Option<u64>,
    pub machine_uptime_s: Option<u64>,
    /// IANA name when known (`Europe/Kyiv`).
    pub time_zone: Option<String>,
    pub utc_offset_minutes: Option<i32>,
    pub locale: Option<String>,
    /// `windows_service`, `console` or `unknown`.
    pub run_as: String,
    /// `installed` (under Program Files / /opt / /usr), `elsewhere` or `unknown` — never the path.
    pub exe_location: String,
    /// Level 2 only.
    pub hostname: Option<String>,
}

/// The gateway process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Process {
    pub pid: u32,
    pub started_at: String,
    pub uptime_s: u64,
    /// Starts of the gateway in the 24 h before this report.
    pub starts_last_24h: Option<u32>,
    /// How the previous run ended: `graceful`, `unclean` (power cut, killed), `crash` (a
    /// panic record was left), or `null` for a first run.
    pub previous_stop: Option<String>,
    pub rss_bytes: Option<u64>,
    pub rss_peak_bytes: Option<u64>,
    pub threads: Option<u32>,
    /// File descriptors (Unix) or handles (Windows).
    pub open_handles: Option<u64>,
    pub db_main_bytes: Option<u64>,
    pub db_secure_bytes: Option<u64>,
    pub wal_bytes: Option<u64>,
    pub data_disk_free_bytes: Option<u64>,
    pub telemetry_queue_bytes: Option<u64>,
    /// Reports dropped from the full queue since the installation began.
    pub telemetry_dropped: u64,
    /// Reports set aside since the installation began: the collector refused each (a 4xx other
    /// than 408 / 429) three times; kept on the PC, never sent again. 0 from older senders.
    pub telemetry_set_aside: u64,
}

/// One register. `ordinal` — its place in the installation (by the order it was added).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Register {
    pub ordinal: u32,
    /// Public data (printed on every receipt). `""` when the stored one is not a number token.
    pub fiscal_number: String,
    /// `test` or `production`.
    pub mode: String,
    pub node_mode: String,
    pub shift_state: String,
    pub free_offline_codes: u64,
    pub offline_seconds_this_month: u64,
    pub held_documents: u64,
    pub oldest_non_terminal_age_s: Option<u64>,
    /// How many of the register's documents are not in a final state at report time — in
    /// flight, or resting offline (`OFFLINE_LOCAL_ACK`) until the drain. The period counts
    /// ([`Counters::documents`]) hold final documents only. Absent from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_final_documents: Option<u64>,
    /// Not read today (the key is not opened for a report): always `null` in schema 1 senders
    /// that cannot read it.
    pub key_expires_in_days: Option<i64>,
    /// Whether a shift was ever opened on this register on this gateway. A register gets its
    /// offline codes only once it works, so "few offline codes" means something only when
    /// `true`. Absent (`null`) from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift_ever_opened: Option<bool>,
    /// When the register's current shift was opened (RFC 3339, UTC): the business time of
    /// its opening document. `null` while no shift is open, when that is not known, and from
    /// older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift_opened_at: Option<String>,
    /// How long that shift had been open when the report was made, seconds (the gateway's
    /// own figure). Absent whenever `shift_opened_at` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift_open_s: Option<u64>,
    /// The business's tax number the register is configured with — the ЄДРПОУ, or for a sole
    /// proprietor the taxpayer number (`[0-9A-Za-z-]{1,32}`). Absent from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_number: Option<String>,
    /// The business's name as the receipt header prints it (one line, at most 120
    /// characters). Absent when not set, and from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_name: Option<String>,
    /// The shop's name as the receipt header prints it (one line, at most 120 characters).
    /// Absent when not set, and from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point_name: Option<String>,
    /// The shop's address as the receipt header prints it (one line, at most 120 characters).
    /// Absent when not set, and from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// How many DETACHED shifts the register holds at report time — shifts closed offline whose
    /// Z the tax service has not received yet, after which the next shift was opened (a long
    /// outage). Absent when there are none, and from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_shifts: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counters {
    /// The documents that reached a FINAL state in the period (the sinks of the document state
    /// machine: `ACK`, `REJECTED`, `CANCELLED`, `REQUIRES_MANUAL_RECONCILIATION`, `ABORTED`),
    /// by register × type × state — each document once, in the period it ended in. Older
    /// senders: every document whose state changed in the period, by type × its state then,
    /// for the whole PC (no `register_ordinal`).
    #[serde(default)]
    pub documents: Vec<DocCount>,
    /// Refusals answered to the client in the period, by register and code.
    #[serde(default)]
    pub refusals: Vec<CodeCount>,
    /// The tax service's non-OK answers in the period, by register and code.
    #[serde(default)]
    pub tax_service_errors: Vec<CodeCount>,
    /// Wire round trip of accepted online sales in the period.
    pub online_sale_latency_ms: Option<Histogram>,
    /// The offline codes of each register in the period (registers with any). Absent from
    /// older senders.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offline_codes: Vec<OfflineCodes>,
}

/// One register's offline codes in a report's period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineCodes {
    pub register_ordinal: u32,
    /// Codes the tax service gave that were stored (new ones).
    #[serde(default)]
    pub received: u64,
    /// Codes it gave again that the register already held (not stored twice).
    #[serde(default)]
    pub deduped: u64,
    /// Codes a document used.
    #[serde(default)]
    pub spent: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocCount {
    /// The register ([`Register::ordinal`]). Absent: the whole PC (an older sender).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_ordinal: Option<u32>,
    pub doc_type: String,
    pub state: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeCount {
    pub register_ordinal: Option<u32>,
    pub code: String,
    pub count: u64,
}

/// `counts[i]` — values `<= upper_bounds_ms[i]` (and above the previous bound); the last count
/// is everything above the last bound (`counts.len() == upper_bounds_ms.len() + 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Histogram {
    #[serde(default)]
    pub upper_bounds_ms: Vec<u64>,
    #[serde(default)]
    pub counts: Vec<u64>,
}

/// One row of the problem journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// 16 hex digits over (source, kind, code) — the same on every installation.
    pub fingerprint: String,
    /// `OUR_DEFECT`, `TAX_SERVICE`, `ENVIRONMENT`, `OPERATOR_ACTION`, `KNOWN_DIFFERENCE`.
    pub class: String,
    /// `AUDIT`, `REFUSAL`, `DPS`, `WATCHDOG`, `LEDGER`, `PROCESS`, `CRASH`, `LOG`, `COMPANION`.
    pub source: String,
    pub kind: String,
    pub code: String,
    pub register_ordinal: Option<u32>,
    pub count: u64,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub gateway_version: String,
    /// The newest document the problem was seen on.
    pub document: Option<DocRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocRef {
    /// The register's own document number (ЛНД).
    pub local_number: i64,
    /// The tax service's fiscal number (online) …
    pub fiscal_number: Option<String>,
    /// … or the offline one.
    pub offline_fiscal_number: Option<i64>,
    pub doc_type: String,
    pub state: String,
}

/// A panic of the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crash {
    pub at: String,
    pub version: String,
    /// The commit the binary was built from (to match symbols), when the build set it.
    pub git_sha: Option<String>,
    pub thread: Option<String>,
    /// `file:line` of the panic.
    pub location: Option<String>,
    /// SHA-256 (hex) of the message — level 1 (tells repeats apart without the text).
    pub message_sha256: String,
    /// Level 2 only.
    pub message: Option<String>,
    /// Frames as `symbol` / `file:line`, capped.
    #[serde(default)]
    pub backtrace: Vec<String>,
    /// Whether the process ended with it (a task's panic leaves the process running).
    pub fatal: bool,
}

/// ERROR / WARN log events, counted by call site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogError {
    pub target: String,
    /// `file:line`.
    pub location: String,
    /// `ERROR` or `WARN`.
    pub level: String,
    pub count: u64,
    pub first_at: String,
    pub last_at: String,
    /// Level 2 only, truncated.
    pub last_message: Option<String>,
}

/// A related service, from its heartbeat file ([`Heartbeat`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Companion {
    pub component: String,
    /// The heartbeat's `version` as written (at most 64 characters) — a companion names its
    /// exact build there the gateway's way, `0.1.0+<short git commit>`.
    pub version: Option<String>,
    pub pid: Option<u32>,
    pub started_at: Option<String>,
    pub updated_at: Option<String>,
    /// `state == "stale"`.
    pub stale: bool,
    /// `stopped` (`counters.stopped == 1` — ended on its own), `alive` (`updated_at` within
    /// 180 s) or `stale` (older: killed, crashed, hung, or its host — e.g. 1C for the tee —
    /// is not running).
    pub state: String,
    /// Where the component runs, as its heartbeat says (every field optional).
    #[serde(default)]
    pub host: BTreeMap<String, Option<HostScalar>>,
    pub rss_bytes: Option<u64>,
    #[serde(default)]
    pub counters: BTreeMap<String, u64>,
    #[serde(default)]
    pub last_errors: Vec<CompanionError>,
    /// The heartbeat's `counters_since`, as written (at most 32 characters): `install` — its
    /// counters count since the companion was installed (they survive its restarts); absent —
    /// since `started_at` (this run). Absent from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counters_since: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionError {
    pub at: String,
    pub kind: String,
    /// Level 2 only.
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PcClock {
    /// This PC ahead of the tax service (negative: behind), milliseconds.
    pub skew_ms: i64,
    pub checked_at: String,
}

/// Level 2: one problem document in full, and its chain neighbour(s).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Case {
    pub problem_fingerprint: String,
    pub register_ordinal: Option<u32>,
    pub fiscal_number: String,
    pub document: CaseDocument,
    /// The document before it in the register's chain (when the problem is about order).
    #[serde(default)]
    pub neighbours: Vec<CaseDocument>,
    /// A part was cut to fit `[telemetry] max_case_bytes`.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseDocument {
    pub local_number: i64,
    pub doc_type: String,
    pub state: String,
    pub fs_mode: String,
    pub business_ts: String,
    pub fiscal_number: Option<String>,
    pub offline_fiscal_number: Option<i64>,
    /// The canonical command as received (JSON text).
    pub command_json: Option<String>,
    /// The document XML we built (unsigned form).
    pub unsigned_xml: Option<String>,
    #[serde(default)]
    pub state_history: Vec<StateEvent>,
    #[serde(default)]
    pub tax_service_answers: Vec<Answer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateEvent {
    pub at: String,
    pub event: String,
    pub severity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub attempt_no: i64,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub outcome_kind: Option<String>,
    pub status_code: Option<i64>,
    pub message: Option<String>,
}

/// The pulse: "this gateway is alive".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pulse {
    pub schema_version: u32,
    pub install_id: String,
    /// Grows by one per pulse of this process run (restarts at 1).
    pub seq: u64,
    /// When the pulse was made (RFC 3339, UTC, whole seconds). A pulse is sent at once and
    /// never queued, so the collector's receive time minus this is the PC clock's difference
    /// from the collector's plus the pulse's travel time.
    pub sent_at: String,
    /// The release version (`0.1.0`) — see [`Gateway::version`].
    pub version: String,
    pub uptime_s: u64,
    pub registers_total: u32,
    /// In STOP_MODE or BLOCKED.
    pub registers_stopped: u32,
    pub consent_level: u8,
    /// `start` — the first pulse after the service came up; `stopping` — the best-effort last
    /// one of a graceful stop; `null` — an ordinary pulse. A gateway that stops sending pulses
    /// without a `stopping` one has died (or its PC lost power / network).
    #[serde(default)]
    pub event: Option<PulseEvent>,
    /// The exact build: `<version>+<short git commit>`, with `.dirty` appended when the
    /// source tree had uncommitted changes, `<version>+unknown` when the build had no git
    /// checkout (`0.1.0+16706dfe`). Two programs with the same `version` and a different
    /// `build` are different programs. Absent from older senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The target triple the program was built for (`x86_64-pc-windows-msvc`,
    /// `i686-win7-windows-gnu`) — which of the builds runs on this PC. Absent from older
    /// senders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// What a pulse marks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PulseEvent {
    Start,
    Stopping,
    /// A value a newer sender knows and this reader does not.
    #[serde(other)]
    Other,
}

/// A related service's heartbeat file (`<companions_dir>/*.heartbeat.json`), rewritten by the
/// service every 60 s. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub schema_version: u32,
    pub component: String,
    pub version: String,
    pub pid: u32,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub rss_bytes: Option<u64>,
    #[serde(default)]
    pub counters: BTreeMap<String, u64>,
    #[serde(default)]
    pub last_errors: Vec<HeartbeatError>,
    /// Optional: where the component runs (flat; every field optional and may be `null`).
    #[serde(default)]
    pub host: BTreeMap<String, Option<HostScalar>>,
    /// Optional: since when `counters` count — `install` (kept across the component's
    /// restarts); absent — since `started_at`. Forwarded as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counters_since: Option<String>,
}

/// A scalar of a heartbeat's `host` object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HostScalar {
    Int(i64),
    Flag(bool),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatError {
    pub at: String,
    pub kind: String,
    #[serde(default)]
    pub text: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_is_the_golden_one_and_takes_no_other_field() {
        let card: AdmissionCard = serde_json::from_str(golden::CARD).unwrap();
        assert_eq!(card.registers.len(), 2);
        assert_eq!(serde_json::to_string(&card).unwrap(), golden::CARD);
        for (at, more) in [
            ("{\"schema_version\"", "{\"problems\":[],\"schema_version\""),
            ("{\"fiscal_number\"", "{\"address\":\"x\",\"fiscal_number\""),
        ] {
            let body = golden::CARD.replacen(at, more, 1);
            assert_ne!(body, golden::CARD);
            assert!(
                serde_json::from_str::<AdmissionCard>(&body).is_err(),
                "{body}"
            );
        }
    }

    /// The three admission answers are exactly the golden bodies, both ways; an ordinary answer
    /// (an old collector's included) carries no admission; a value of a newer collector reads.
    #[test]
    fn admission_answers_carry_the_admission_alone_and_ordinary_answers_none() {
        let read = |body: &str| {
            serde_json::from_str::<AdmissionAnswer>(body)
                .ok()
                .map(|a| a.admission)
        };
        for (admission, body) in [
            (Admission::Waiting, golden::WAITING),
            (Admission::Admitted, golden::ADMITTED),
            (Admission::Refused, golden::REFUSED),
        ] {
            assert_eq!(
                serde_json::to_string(&AdmissionAnswer { admission }).unwrap(),
                body
            );
            assert_eq!(read(body), Some(admission));
        }
        for body in [golden::ORDINARY, golden::OLD_COLLECTOR, "{}", "ok", ""] {
            assert_eq!(read(body), None, "{body}");
        }
        assert_eq!(
            read(r#"{"admission":"on_holiday","x":1}"#),
            Some(Admission::Unknown)
        );
        let a: Advice = serde_json::from_str(golden::ORDINARY).unwrap();
        assert_eq!(serde_json::to_string(&a).unwrap(), golden::ORDINARY);
        assert_eq!(
            serde_json::to_string(&Advice::default()).unwrap(),
            golden::OLD_COLLECTOR
        );
    }

    /// `shift_ever_opened` is additive: an older sender's register line reads without it, and
    /// a line that has none sends no key.
    #[test]
    fn shift_ever_opened_is_optional_and_travels_as_sent() {
        let reg = r#"{"ordinal":1,"fiscal_number":"4000000001","mode":"test","node_mode":"ONLINE",
            "shift_state":"CLOSED","free_offline_codes":0,"offline_seconds_this_month":0,
            "held_documents":0,"oldest_non_terminal_age_s":null,"key_expires_in_days":null"#;
        let old: Register = serde_json::from_str(&format!("{reg}}}")).unwrap();
        assert_eq!(old.shift_ever_opened, None);
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("shift_ever_opened"));
        for v in [false, true] {
            let r: Register =
                serde_json::from_str(&format!("{reg},\"shift_ever_opened\":{v}}}")).unwrap();
            assert_eq!(r.shift_ever_opened, Some(v));
            assert!(serde_json::to_string(&r)
                .unwrap()
                .contains(&format!("\"shift_ever_opened\":{v}")));
        }
        // `shift_opened_at` likewise.
        assert_eq!(old.shift_opened_at, None);
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("shift_opened_at"));
        let open: Register = serde_json::from_str(&format!(
            "{reg},\"shift_opened_at\":\"2026-12-14T06:01:00Z\"}}"
        ))
        .unwrap();
        assert_eq!(
            open.shift_opened_at.as_deref(),
            Some("2026-12-14T06:01:00Z")
        );
        // The shift's duration and what names the register: absent from older senders, as
        // sent from newer ones.
        assert_eq!(
            (
                old.shift_open_s,
                old.tax_number.as_deref(),
                old.point_name.as_deref(),
                old.address.as_deref()
            ),
            (None, None, None, None)
        );
        let named: Register = serde_json::from_str(&format!(
            "{reg},\"shift_open_s\":3600,\"tax_number\":\"12345678\",\
             \"point_name\":\"Кава на розі\",\"address\":\"вул. Тиха, 1\"}}"
        ))
        .unwrap();
        assert_eq!(named.shift_open_s, Some(3600));
        assert_eq!(named.tax_number.as_deref(), Some("12345678"));
        assert_eq!(named.point_name.as_deref(), Some("Кава на розі"));
        assert_eq!(named.address.as_deref(), Some("вул. Тиха, 1"));
    }

    /// The period's documents by register and the register's not-final count are additive: an
    /// older sender's lines read without them (the per-PC meaning), a line without them sends
    /// no key, and the reader of before — these structs as they were — reads a newer line.
    #[test]
    fn documents_by_register_and_the_not_final_count_are_additive_both_ways() {
        let old: DocCount =
            serde_json::from_str(r#"{"doc_type":"SELL","state":"ACK","count":3}"#).unwrap();
        assert_eq!(old.register_ordinal, None, "an older sender: the whole PC");
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("register_ordinal"));
        let new = DocCount {
            register_ordinal: Some(2),
            ..old.clone()
        };
        let text = serde_json::to_string(&new).unwrap();
        assert_eq!(serde_json::from_str::<DocCount>(&text).unwrap(), new);

        /// `DocCount` before the register was added.
        #[derive(Deserialize)]
        struct OldDocCount {
            doc_type: String,
            state: String,
            count: u64,
        }
        let read: OldDocCount = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (read.doc_type.as_str(), read.state.as_str(), read.count),
            ("SELL", "ACK", 3)
        );

        let reg = r#"{"ordinal":1,"fiscal_number":"4000000001","mode":"test","node_mode":"ONLINE",
            "shift_state":"CLOSED","free_offline_codes":0,"offline_seconds_this_month":0,
            "held_documents":0,"oldest_non_terminal_age_s":null,"key_expires_in_days":null"#;
        let old: Register = serde_json::from_str(&format!("{reg}}}")).unwrap();
        assert_eq!(old.not_final_documents, None);
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("not_final_documents"));
        let new: Register =
            serde_json::from_str(&format!("{reg},\"not_final_documents\":7}}")).unwrap();
        assert_eq!(new.not_final_documents, Some(7));

        /// `Register` before the not-final count (its required fields).
        #[derive(Deserialize)]
        struct OldRegister {
            ordinal: u32,
            held_documents: u64,
        }
        let read: OldRegister =
            serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
        assert_eq!((read.ordinal, read.held_documents), (1, 0));
    }

    /// The detached-shift count is additive both ways: an older sender's register reads without
    /// it, a register without detached shifts sends no key (its line is byte-for-byte as before),
    /// and a reader of before — every field of `Register` as it was, no `deny_unknown_fields` —
    /// reads a newer register and a newer whole report.
    #[test]
    fn the_detached_shift_count_is_additive_both_ways() {
        let reg = r#"{"ordinal":1,"fiscal_number":"4000000001","mode":"test","node_mode":"OFFLINE",
            "shift_state":"OPENED_LOCAL_PENDING_DRAIN","free_offline_codes":5,
            "offline_seconds_this_month":60,"held_documents":0,"oldest_non_terminal_age_s":null,
            "key_expires_in_days":null"#;
        let old: Register = serde_json::from_str(&format!("{reg}}}")).unwrap();
        assert_eq!(old.detached_shifts, None);
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("detached_shifts"));
        let new = Register {
            detached_shifts: Some(2),
            ..old
        };
        let text = serde_json::to_string(&new).unwrap();
        assert!(text.contains("\"detached_shifts\":2"), "{text}");
        assert_eq!(serde_json::from_str::<Register>(&text).unwrap(), new);

        /// `Register` before the count: every field it had, as it had them.
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct RegisterBefore {
            ordinal: u32,
            fiscal_number: String,
            mode: String,
            node_mode: String,
            shift_state: String,
            free_offline_codes: u64,
            offline_seconds_this_month: u64,
            held_documents: u64,
            oldest_non_terminal_age_s: Option<u64>,
            #[serde(default)]
            not_final_documents: Option<u64>,
            key_expires_in_days: Option<i64>,
            #[serde(default)]
            shift_ever_opened: Option<bool>,
            #[serde(default)]
            shift_opened_at: Option<String>,
            #[serde(default)]
            shift_open_s: Option<u64>,
            #[serde(default)]
            tax_number: Option<String>,
            #[serde(default)]
            org_name: Option<String>,
            #[serde(default)]
            point_name: Option<String>,
            #[serde(default)]
            address: Option<String>,
        }
        let read: RegisterBefore = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (
                read.ordinal,
                read.shift_state.as_str(),
                read.free_offline_codes
            ),
            (1, "OPENED_LOCAL_PENDING_DRAIN", 5)
        );

        /// A whole report as a reader of before takes it: its registers as they were.
        #[derive(Deserialize)]
        struct ReportBefore {
            install_id: String,
            #[serde(default)]
            registers: Vec<RegisterBefore>,
        }
        let report = format!(
            r#"{{"schema_version":1,"consent_level":1,"install_id":"00112233445566778899aabbccddeeff",
                "seq":1,"sent_at":"2026-12-21T00:00:00Z",
                "period":{{"from":"2026-12-20T23:45:00Z","to":"2026-12-21T00:00:00Z"}},
                "gateway":{{"version":"0.2.2","git_sha":null,"started_at":"2026-12-20T00:00:00Z",
                            "uptime_s":1}},
                "pc_clock":null,"registers":[{text}]}}"#
        );
        let both: Report = serde_json::from_str(&report).unwrap();
        assert_eq!(both.registers, vec![new]);
        let read: ReportBefore = serde_json::from_str(&report).unwrap();
        assert_eq!(
            (read.install_id.len(), read.registers.len()),
            (32, 1),
            "the reader of before reads the newer report"
        );
    }

    /// The offline codes per register are additive: an older sender's counters read without
    /// them and a report without any sends no key; the reader of before reads a newer one.
    #[test]
    fn the_offline_codes_per_register_are_additive_both_ways() {
        let old: Counters = serde_json::from_str(r#"{"documents":[],"refusals":[]}"#).unwrap();
        assert!(old.offline_codes.is_empty());
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("offline_codes"));
        let new = Counters {
            offline_codes: vec![OfflineCodes {
                register_ordinal: 2,
                received: 2000,
                deduped: 10,
                spent: 3,
            }],
            ..old
        };
        let text = serde_json::to_string(&new).unwrap();
        assert_eq!(serde_json::from_str::<Counters>(&text).unwrap(), new);
        let partial: OfflineCodes =
            serde_json::from_str(r#"{"register_ordinal":1,"spent":4}"#).unwrap();
        assert_eq!(
            (partial.received, partial.deduped, partial.spent),
            (0, 0, 4)
        );

        /// `Counters` before the offline codes.
        #[derive(Deserialize)]
        struct OldCounters {
            #[serde(default)]
            documents: Vec<DocCount>,
        }
        let read: OldCounters = serde_json::from_str(&text).unwrap();
        assert!(read.documents.is_empty());
    }

    /// The count of reports set aside is additive: 0 from an older sender, and the reader of
    /// before reads a newer process line.
    #[test]
    fn the_reports_set_aside_count_is_additive_both_ways() {
        let old: Process = serde_json::from_str(r#"{"pid":7,"telemetry_dropped":2}"#).unwrap();
        assert_eq!((old.telemetry_dropped, old.telemetry_set_aside), (2, 0));
        let new = Process {
            telemetry_set_aside: 3,
            ..old
        };
        let text = serde_json::to_string(&new).unwrap();
        assert!(text.contains("\"telemetry_set_aside\":3"), "{text}");

        /// `Process` before the count (the figure beside it).
        #[derive(Deserialize)]
        struct OldProcess {
            telemetry_dropped: u64,
        }
        let read: OldProcess = serde_json::from_str(&text).unwrap();
        assert_eq!(read.telemetry_dropped, 2);
    }

    /// `counters_since` is additive in the heartbeat and in the companion line: absent from an
    /// older writer (since the run's start), read as written from a newer one, no key when
    /// absent; the reader of before reads a newer companion line.
    #[test]
    fn counters_since_is_additive_in_the_heartbeat_and_the_companion_line() {
        let beat = r#"{"schema_version":1,"component":"x-mirror","version":"1","pid":1,
            "started_at":"2026-12-11T08:00:00Z","updated_at":"2026-12-11T08:01:00Z""#;
        let old: Heartbeat = serde_json::from_str(&format!("{beat}}}")).unwrap();
        assert_eq!(old.counters_since, None);
        let new: Heartbeat =
            serde_json::from_str(&format!("{beat},\"counters_since\":\"install\"}}")).unwrap();
        assert_eq!(new.counters_since.as_deref(), Some("install"));

        let line = r#"{"component":"x-mirror","version":null,"pid":1,"started_at":null,
            "updated_at":null,"stale":false,"state":"alive","rss_bytes":null"#;
        let old: Companion = serde_json::from_str(&format!("{line}}}")).unwrap();
        assert_eq!(old.counters_since, None);
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("counters_since"));
        let new = Companion {
            counters_since: Some("install".into()),
            ..old
        };
        let text = serde_json::to_string(&new).unwrap();
        assert_eq!(serde_json::from_str::<Companion>(&text).unwrap(), new);

        /// `Companion` before `counters_since` (the fields that tell a run).
        #[derive(Deserialize)]
        struct OldCompanion {
            pid: Option<u32>,
            started_at: Option<String>,
        }
        let read: OldCompanion = serde_json::from_str(&text).unwrap();
        assert_eq!((read.pid, read.started_at), (Some(1), None));
    }

    #[test]
    fn a_heartbeat_reads_with_unknown_fields_and_defaults() {
        let hb: Heartbeat = serde_json::from_str(
            r#"{"schema_version":1,"component":"webcheck-mirror","version":"1.2","pid":123,
                "started_at":"2026-12-11T08:00:00Z","updated_at":"2026-12-11T08:01:00Z",
                "rss_bytes":null,"something_new":true}"#,
        )
        .unwrap();
        assert_eq!(hb.component, "webcheck-mirror");
        assert!(hb.counters.is_empty() && hb.last_errors.is_empty());
    }

    #[test]
    fn an_envelope_with_an_extra_field_and_no_optional_sections_reads() {
        let r: Report = serde_json::from_str(
            r#"{"schema_version":1,"consent_level":1,"install_id":"ab","seq":3,
                "sent_at":"2026-12-11T10:00:00Z",
                "period":{"from":"2026-12-11T09:45:00Z","to":"2026-12-11T10:00:00Z"},
                "gateway":{"version":"0.1.0","git_sha":null,"started_at":"2026-12-11T08:00:00Z",
                           "uptime_s":7200,"a_new_field":[1,2]},
                "from_the_future":{"x":1}}"#,
        )
        .unwrap();
        assert_eq!(r.seq, 3);
        assert!(r.registers.is_empty() && r.problems.is_empty() && r.crashes.is_empty());
        assert!(r.cases.is_none() && r.user_reports.is_empty() && r.pc_clock.is_none());
        assert_eq!(r.process, Process::default());
        assert_eq!(r.cases_dropped, 0);
        let p: Pulse = serde_json::from_str(
            r#"{"schema_version":1,"install_id":"ab","seq":1,"sent_at":"t","version":"v",
                "uptime_s":1,"registers_total":2,"registers_stopped":0,"consent_level":1,
                "event":"stopping","more":true}"#,
        )
        .unwrap();
        assert_eq!(p.event, Some(PulseEvent::Stopping));
        let p: Pulse = serde_json::from_str(
            r#"{"schema_version":1,"install_id":"ab","seq":1,"sent_at":"t","version":"v",
                "uptime_s":1,"registers_total":2,"registers_stopped":0,"consent_level":1,
                "event":"hibernating"}"#,
        )
        .unwrap();
        assert_eq!(p.event, Some(PulseEvent::Other));
        let a: Advice = serde_json::from_str(r#"{"latest_version":"0.2.0","x":1}"#).unwrap();
        assert_eq!(
            a,
            Advice {
                latest_version: Some("0.2.0".into()),
                notice: None
            }
        );
        let a: Advice = serde_json::from_str("{}").unwrap();
        assert_eq!(a, Advice::default());
    }

    #[test]
    fn cases_are_absent_unless_present() {
        let pulse = Pulse {
            schema_version: SCHEMA_VERSION,
            install_id: "x".into(),
            seq: 1,
            sent_at: "t".into(),
            version: "v".into(),
            uptime_s: 1,
            registers_total: 1,
            registers_stopped: 0,
            consent_level: 1,
            event: Some(PulseEvent::Start),
            build: None,
            target: None,
        };
        let text = serde_json::to_string(&pulse).unwrap();
        assert!(text.contains("\"schema_version\":1"));
        assert!(text.contains("\"event\":\"start\""));
    }

    /// `build` and `target` are additive: an older sender's envelope reads with them absent, a
    /// newer one carries them, and a sender that has none sends no key.
    #[test]
    fn build_and_target_are_optional_and_travel_as_sent() {
        let old: Pulse = serde_json::from_str(
            r#"{"schema_version":1,"install_id":"ab","seq":1,"sent_at":"t","version":"0.1.0",
                "uptime_s":1,"registers_total":2,"registers_stopped":0,"consent_level":1}"#,
        )
        .unwrap();
        assert_eq!((old.build, old.target), (None, None));
        let new: Pulse = serde_json::from_str(
            r#"{"schema_version":1,"install_id":"ab","seq":1,"sent_at":"t","version":"0.1.0",
                "uptime_s":1,"registers_total":2,"registers_stopped":0,"consent_level":1,
                "build":"0.1.0+16706dfe.dirty","target":"i686-win7-windows-gnu"}"#,
        )
        .unwrap();
        assert_eq!(new.build.as_deref(), Some("0.1.0+16706dfe.dirty"));
        assert_eq!(new.target.as_deref(), Some("i686-win7-windows-gnu"));
        let text = serde_json::to_string(&Pulse {
            build: None,
            target: None,
            ..new.clone()
        })
        .unwrap();
        assert!(
            !text.contains("build") && !text.contains("target"),
            "{text}"
        );
        assert_eq!(
            serde_json::from_str::<Pulse>(&serde_json::to_string(&new).unwrap()).unwrap(),
            new
        );

        let gw: Gateway = serde_json::from_str(
            r#"{"version":"0.1.0","git_sha":null,"started_at":"s","uptime_s":1}"#,
        )
        .unwrap();
        assert_eq!((gw.build, gw.target), (None, None));
        let gw: Gateway = serde_json::from_str(
            r#"{"version":"0.1.0","git_sha":null,"started_at":"s","uptime_s":1,
                "build":"0.1.0+unknown","target":"x86_64-pc-windows-msvc"}"#,
        )
        .unwrap();
        assert_eq!(gw.build.as_deref(), Some("0.1.0+unknown"));
        assert_eq!(gw.target.as_deref(), Some("x86_64-pc-windows-msvc"));
    }
}
