//! The problem journal — one place that answers "what went wrong on this gateway".
//!
//! A PROBLEM is a fingerprint — (source, kind, code), never a register, a document or any text
//! — with its [`ProblemClass`], a count, the first and last time it was seen, the register it
//! happened on (`''` — the gateway as a whole) and the gateway version that saw it last
//! (migration `045_problem_journal.sql`, [`store`]).
//!
//! **Sources** — all read-only observers, run by ONE supervisor loop ([`journal`]):
//! * the audit log: WARNING / ERROR / CRITICAL rows, typed by `event_type` and an allow-listed
//!   code field (`code`, `dps_code`, `error_code`), never by payload text ([`safe_code`]);
//! * the tax service's answers: the `STAGE_SEND_*` audit rows of the send stage, with the
//!   answer code read from `transport_trace` by its key;
//! * refusals answered to the client, by error code — a cheap in-memory counter bumped by the
//!   ingress core as it answers ([`tally`], the one hook: a mutex-guarded map increment,
//!   no I/O, no await);
//! * a watchdog: a document resting in a non-terminal state, a register in STOP_MODE /
//!   BLOCKED / CRYPTO_DEGRADED / GOING_*, a held document — each longer than its threshold
//!   (`[problems]`), counted once per onset;
//! * the PC clock (K4): its audit row per change (`PC_CLOCK_SKEWED`) and, from the shared
//!   check state, "could not be checked";
//! * the ledger oracle — a seam ([`journal::LedgerCheck`]); see its docs for why production
//!   runs none;
//! * a previous unclean stop — the run marker in `gateway_meta` ([`journal::note_start`]).
//!
//! **Class** — a small typed table from (source, kind, code) to a class ([`classify`]); an
//! unknown pair is [`ProblemClass::OurDefect`] (fail closed, like `error_routing`).
//!
//! Nothing on the fiscal path reads or waits on any of this: the journal's writes are single
//! statements on its own table, outside every transaction of the write path, never under a
//! register's write lease (frozen invariants #1, #2).

pub mod journal;
pub mod report;
pub mod store;
pub mod tally;

use sha2::{Digest, Sha256};

use crate::services::offline_sync::offline_code_replenish::EVENT_CODES_REQUEST_NOT_SENT;
use crate::services::reconciliation::boot_phase::SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT;
use crate::services::reconciliation::tax_answer_rows;

/// The gateway's version as the journal and the reports name it: the package version, plus
/// the commit when the build was given one (`PRRO_GIT_SHA` at compile time).
pub fn gateway_version() -> String {
    match git_sha() {
        Some(sha) => format!("{}+{}", env!("CARGO_PKG_VERSION"), sha),
        None => env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// The commit the binary was built from, when the build set `PRRO_GIT_SHA`.
pub fn git_sha() -> Option<&'static str> {
    option_env!("PRRO_GIT_SHA").filter(|s| safe_kind_like(s, 40))
}

fn safe_kind_like(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// What a problem most likely is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProblemClass {
    /// Our defect suspected — also every (source, kind, code) the table does not know.
    OurDefect,
    /// The tax service refused or failed.
    TaxService,
    /// This PC's surroundings: the network, the clock, the key's validity, the power.
    Environment,
    /// The operator has to do something (open a shift, decide on a held document, …).
    OperatorAction,
    /// A known difference: the till program sends something the gateway does not take.
    KnownDifference,
}

impl ProblemClass {
    /// Display order.
    pub const ALL: [Self; 5] = [
        Self::OurDefect,
        Self::TaxService,
        Self::Environment,
        Self::OperatorAction,
        Self::KnownDifference,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OurDefect => "OUR_DEFECT",
            Self::TaxService => "TAX_SERVICE",
            Self::Environment => "ENVIRONMENT",
            Self::OperatorAction => "OPERATOR_ACTION",
            Self::KnownDifference => "KNOWN_DIFFERENCE",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }

    /// The class in words (admin page and `prro admin problems`).
    pub fn title_uk(self) -> &'static str {
        match self {
            Self::OurDefect => "Можлива вада шлюзу",
            Self::TaxService => "Податкова служба",
            Self::Environment => "Середовище: мережа, годинник, ключ, живлення",
            Self::OperatorAction => "Потрібна дія оператора",
            Self::KnownDifference => "Відома відмінність касової програми",
        }
    }
}

/// Where a problem was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    Audit,
    Refusal,
    Dps,
    Watchdog,
    Ledger,
    Process,
    /// A panic record (`telemetry::crash`).
    Crash,
    /// ERROR / WARN log events by call site (`telemetry::logs`).
    Log,
    /// A related service's heartbeat (`telemetry::companions`).
    Companion,
    /// Memory, disk, database size.
    Resource,
    /// "Повідомити про проблему".
    User,
}

impl Source {
    pub const ALL: [Self; 11] = [
        Self::Audit,
        Self::Refusal,
        Self::Dps,
        Self::Watchdog,
        Self::Ledger,
        Self::Process,
        Self::Crash,
        Self::Log,
        Self::Companion,
        Self::Resource,
        Self::User,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audit => "AUDIT",
            Self::Refusal => "REFUSAL",
            Self::Dps => "DPS",
            Self::Watchdog => "WATCHDOG",
            Self::Ledger => "LEDGER",
            Self::Process => "PROCESS",
            Self::Crash => "CRASH",
            Self::Log => "LOG",
            Self::Companion => "COMPANION",
            Self::Resource => "RESOURCE",
            Self::User => "USER",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }
}

// ── kinds the journal mints itself ───────────────────────────────────────────────────────────

/// A refusal answered to the client (code = the answer's `error_code`).
pub const KIND_INGRESS_REFUSED: &str = "INGRESS_REFUSED";
/// A document resting in a non-terminal state (code = the state).
pub const KIND_DOC_STUCK: &str = "DOC_STUCK";
/// A register resting in a mode that needs attention (code = the mode).
pub const KIND_NODE_MODE_STUCK: &str = "NODE_MODE_STUCK";
/// A document held for the operator's decision.
pub const KIND_HELD_DOCUMENT: &str = "HELD_DOCUMENT";
/// The PC clock could not be checked several times in a row.
pub const KIND_PC_CLOCK_UNVERIFIED: &str = "PC_CLOCK_UNVERIFIED";
/// The process ended without a graceful stop (power cut, killed, crashed hard).
pub const KIND_UNCLEAN_STOP: &str = "UNCLEAN_STOP";
/// The service stopped because one of its own loops failed.
pub const KIND_FAILED_STOP: &str = "FAILED_STOP";
/// The ledger oracle found a breach (code = the breach's kind).
pub const KIND_LEDGER_INVARIANT: &str = "LEDGER_INVARIANT";
/// A normal release waited the configured days for a moment with every shift closed and
/// installs between documents from then on — the audit row's event type (code = the release's
/// version, `V<major>_<minor>_<patch>`). Written once per pending release.
pub const KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT: &str = "UPDATE_WAITED_FOR_CLOSED_SHIFT";

/// A panic (code = its `file:line`).
pub const KIND_PANIC: &str = "PANIC";
/// ERROR / WARN log events at one call site (code = `file:line`).
pub const KIND_LOG_ERROR: &str = "LOG_ERROR";
pub const KIND_LOG_WARN: &str = "LOG_WARN";
/// A related service's heartbeat is old (code = the component).
pub const KIND_COMPANION_STALE: &str = "COMPANION_STALE";
/// A heartbeat file cannot be read.
pub const KIND_COMPANION_MALFORMED: &str = "COMPANION_MALFORMED";
pub const KIND_MEMORY_HIGH: &str = "MEMORY_HIGH";
pub const KIND_MEMORY_GROWTH: &str = "MEMORY_GROWTH";
pub const KIND_DISK_LOW: &str = "DISK_LOW";
pub const KIND_DB_LARGE: &str = "DB_LARGE";
pub const KIND_USER_REPORT: &str = "USER_REPORT";

/// Source files whose WARN lines are about the surroundings (the network, the tax service's
/// reachability, the clock), not about us. `cashier_roles_refresh.rs`: the cashiers' roles are
/// re-read from the tax service, and its WARN is the service not answering.
/// `sqlx-core/src/logger.rs` (a dependency's file, as [`dependency_relative`] names it): its only
/// WARN is a statement that took over a second — a slow or busy disk.
pub const ENVIRONMENT_LOG_TARGETS: [&str; 5] = [
    "return_online_probe.rs",
    "clock_check.rs",
    "transports/",
    "cashier_roles_refresh.rs",
    "sqlx-core/src/logger.rs",
];

/// A dependency's source path in cargo's registry —
/// `…/registry/src/<registry directory>/<crate>-<version>/<rest>` — as `<crate>/<rest>`: without
/// the registry directory (its name carries a hash that changes with the toolchain) and without
/// the version (it changes with every dependency bump), so a problem raised there keeps its
/// fingerprint across both. `None` for every other path: ours stay as they are.
pub fn dependency_relative(path: &str) -> Option<String> {
    const REGISTRY: &str = "registry/src/";
    let at = path.find(REGISTRY)?;
    if at > 0 && !path[..at].ends_with('/') {
        return None;
    }
    let (_registry_dir, rest) = path[at + REGISTRY.len()..].split_once('/')?;
    let (package, rest) = rest.split_once('/')?;
    if package.is_empty() || rest.is_empty() {
        return None;
    }
    Some(format!("{}/{rest}", crate_name(package)))
}

/// `sqlx-core-0.8.6` → `sqlx-core`: the name ends at the first `-` a version follows.
fn crate_name(package: &str) -> &str {
    package
        .match_indices('-')
        .map(|(i, _)| i)
        .find(|&i| looks_like_version(&package[i + 1..]))
        .map_or(package, |i| &package[..i])
}

/// `<major>.<minor>.<patch>`, then anything (`-rc.1`, `+build`).
fn looks_like_version(s: &str) -> bool {
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let mut parts = s.splitn(3, '.');
    let (Some(major), Some(minor), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let patch = rest.split(['-', '+']).next().unwrap_or("");
    digits(major) && digits(minor) && digits(patch)
}

/// `s` as a source location token (`file:line`): `[A-Za-z0-9_/.:-]`, the last 48 characters —
/// a dependency's path first made [`dependency_relative`].
pub fn safe_location(s: &str) -> Option<String> {
    let s = s.replace('\\', "/");
    let s = dependency_relative(&s).unwrap_or(s);
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b'.' | b':' | b'-'))
    {
        return None;
    }
    let start = s.len().saturating_sub(48);
    Some(s[start..].to_string())
}

/// `s` when it is a kind token: `[A-Z][A-Z0-9_]{0,63}` — an event type of our own code.
pub fn safe_kind(s: &str) -> Option<&str> {
    let ok = (1..=64).contains(&s.len())
        && s.as_bytes()[0].is_ascii_uppercase()
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    ok.then_some(s)
}

/// `s` when it is a code token: a tax-service number `-?[0-9]{1,4}`, or an upper-case word
/// `[A-Z][A-Z0-9_]{0,47}`. Nothing else is taken from an audit payload — a fiscal number
/// (10 digits), a name, a sum or a sentence cannot pass.
pub fn safe_code(s: &str) -> Option<&str> {
    let s = s.trim();
    let digits = s.strip_prefix('-').unwrap_or(s);
    let numeric = (1..=4).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
    if numeric {
        return Some(s);
    }
    (s.len() <= 48).then_some(()).and(safe_kind(s))
}

/// A problem's fingerprint: the first 16 hex digits of SHA-256 over (source, kind, code). It
/// names WHAT happened, never where: no register, no document.
pub fn fingerprint(source: Source, kind: &str, code: &str) -> String {
    let digest = Sha256::digest(format!("v1|{}|{kind}|{code}", source.as_str()).as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

// ── the class table ──────────────────────────────────────────────────────────────────────────

/// The class of a (source, kind, code). Unknown → [`ProblemClass::OurDefect`].
pub fn classify(source: Source, kind: &str, code: &str) -> ProblemClass {
    use ProblemClass as C;
    match source {
        Source::Audit => match kind {
            "PC_CLOCK_SKEWED"
            | "RETURN_ONLINE_PROBE_FAILED"
            | "SUPERVISOR_DPS_UNREACHABLE_AT_BOOT"
            | "TRANSPORT_RETRY"
            // No connection to ask for codes over: the request was not sent.
            | EVENT_CODES_REQUEST_NOT_SENT
            | "OPERATOR_KEY_LOAD_FAILED"
            | "RETURN_ONLINE_PROBE_FN_SKIPPED_NO_SIGNER" => C::Environment,
            "KVT2_CONFIRM_HOLD" | "KVT2_CONFIRM_PROLONGED_HOLD" => C::TaxService,
            // The tax service names an older document of ours as its latest, or none at all: it
            // answers late.
            SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT
            | "TIP_GUARD_DEFERRED_ANSWER_BEHIND"
            | "TIP_GUARD_DEFERRED_EMPTY_ANSWER"
            // Its check has one document's id and another's content.
            | tax_answer_rows::DISAGREEMENT_EVENT => C::TaxService,
            // The tax service holds a document of ours that waits for a person's recheck, or that a
            // person ruled "not accepted": a person goes on from here.
            "TIP_GUARD_DEFERRED_UNDECIDED_DOCUMENT"
            | tax_answer_rows::RULED_OUT_DOCUMENT_EVENT => C::OperatorAction,
            // Asked about a document it had just taken, the tax service held none.
            "INLINE_CONFIRM_EMPTY_ANSWER" => C::TaxService,
            // It refused the question about its latest check.
            tax_answer_rows::QUESTION_REFUSED_EVENT => C::TaxService,
            "SUPERVISOR_ENVIRONMENT_MISMATCH"
            | "HOT_ADD_ENVIRONMENT_MISMATCH"
            | "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART"
            | "REGISTRY_RELOAD_DEFERRED_SHIFT_OPEN"
            | "REGISTRY_RELOAD_KEPT_OLD_BINDING"
            | "INGRESS_LISTENER_FN_NOT_PROVISIONED"
            | "REGISTER_HAS_NO_LISTENER"
            // A page-made listener's port is taken by another program, or clashes with the file.
            | crate::runtime::page_listeners::NOT_SERVING_EVENT
            | "CONFIG_KEY_DEPRECATED_IGNORED"
            | "NODE_STATE_BOOT_STOP_MODE_PRESERVED"
            | "NODE_STATE_BOOT_BLOCKED_PRESERVED"
            | "OFFLINE_DRAIN_FN_STOP_MODE"
            | "ADMIN_UI_LOGIN_FAILED"
            | "ADMIN_OPERATOR_REGISTRATION_FAILED"
            | "SHIFT_SENIOR_CLOSE_REFUSED"
            | "SHIFT_RELEASE_REFUSED"
            | "SHIFT_FORCE_SEAM_REFUSED"
            | "OPERATOR_ORPHAN_FN"
            // The gateway used up its attempts at a request of its own
            // (`services::write_path::internal_attempts`): a person goes on from here.
            | "AUTO_Z_ATTEMPTS_EXHAUSTED"
            | "OFFLINE_BEGIN_ATTEMPTS_EXHAUSTED"
            // The excise warnings of a receipt that was issued (`runtime::ingress::convert::
            // ExciseWarningKind`): the operator checks the goods' code, group or stamps.
            | "INGRESS_EXCISE_WARNING_SPIRITS_NO_STAMP"
            | "INGRESS_EXCISE_WARNING_ORDINARY_GROUP"
            | "INGRESS_EXCISE_WARNING_ORDINARY_CODE" => C::OperatorAction,
            // The audit rows of the excise refusals (`runtime::ingress::handler`, code = the
            // refusal's code): the shop's catalogue or the register's settings need attention.
            "INGRESS_EXCISE_REFUSED" | "INGRESS_EXCISE_STAMP_REFUSED" => C::OperatorAction,
            // A normal release found no moment with every shift closed for days and installs
            // between documents from then on (code = its version, `V<major>_<minor>_<patch>`):
            // the shifts of this shop are never all closed — worth knowing, not a defect.
            KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT => C::OperatorAction,
            // The backup folder is on the disk of the live database (the default folder is):
            // advice about the installation, not a defect.
            "BACKUP_ON_SAME_DEVICE" => C::OperatorAction,
            _ => C::OurDefect,
        },
        Source::Dps => match (kind, code) {
            ("STAGE_SEND_TRANSIENT_RETRY", "RETRYABLE_TRANSPORT") => C::Environment,
            ("STAGE_SEND_TRANSIENT_RETRY", _) => C::TaxService,
            ("STAGE_SEND_NODE_BLOCKED", _) | ("STAGE_SEND_OPERATOR_ESCALATION", _) => {
                C::OperatorAction
            }
            ("STAGE_SEND_FN_NOT_REGISTERED", _) => C::OperatorAction,
            // -3: the tax service's own failure.
            (_, "-3") => C::TaxService,
            // -6 no previous Z, -11 the 168 h offline limit, -13/-14 not registered.
            (_, "-6" | "-11" | "-13" | "-14") => C::OperatorAction,
            // Every other refusal of a document we built: ours until shown otherwise.
            _ => C::OurDefect,
        },
        Source::Refusal => match code {
            "NO_OPEN_SHIFT"
            | "SHIFT_ALREADY_OPEN"
            | "SHIFT_NOT_OPEN"
            | "SHIFT_CLOSING"
            | "SHIFT_REQUIRES_MANUAL_RECONCILIATION"
            | "SHIFT_IN_ERROR"
            | "FN_NOT_PROVISIONED"
            | "CASHIER_NOT_FOUND"
            | "UNKNOWN_CASHIER"
            | "CASHIER_NOT_SENIOR"
            | "OFFLINE_DISABLED"
            | "OFFLINE_LIMIT_REACHED"
            | "OFFLINE_CODES_EXHAUSTED"
            | "NODE_BLOCKED"
            | "NODE_STOP_MODE"
            | "STOP_MODE" => C::OperatorAction,
            // The excise refusals (`runtime::ingress::convert`): the shop's catalogue or the
            // register's settings need attention.
            "EXCISE_SALE_NOT_ALLOWED"
            | "EXCISE_UKTZED_REQUIRED"
            | "EXCISE_STAMP_INVALID"
            | "EXCISE_STAMP_REPEATED"
            | "EXCISE_STAMP_COUNT_MISMATCH" => C::OperatorAction,
            "FISCAL_REJECTED" => C::TaxService,
            "READ_ONLY_COMMAND"
            | "UNSUPPORTED_COMMAND"
            | "UNSUPPORTED_COMMAND_TYPE"
            | "FN_MISMATCH"
            | "SCHEMA_VERSION_MISMATCH"
            | "IDEMPOTENCY_CONFLICT"
            | "RAW_FRAMES_UNSUPPORTED"
            | "EMPTY_GOODS"
            | "SECONDARY_TAX_REQUIRES_DUAL_MODE"
            | "MISSING_ITEM_CODE"
            | "ZERO_QUANTITY_LINE"
            | "VALUE_OVERFLOW"
            | "MISSING_PAYMENT_METHOD"
            | "PAYMENT_FORM_INDEX_INVALID"
            | "INACTIVE_PAYMENT_METHOD"
            | "PAYMENT_SLOT_KIND_MISMATCH"
            | "ACQUIRER_SLIP_ON_CASH"
            | "ACQUIRER_SLIP_FORM_MISMATCH"
            | "RETURN_CHECK_NUMBER_NOT_SUPPORTED"
            | "TAX_GROUP_NOT_ALLOWED"
            | "RETURN_CHECK_NUMBER_INVALID" => C::KnownDifference,
            _ => C::OurDefect,
        },
        Source::Watchdog => match (kind, code) {
            (KIND_NODE_MODE_STUCK, "STOP_MODE" | "BLOCKED") => C::OperatorAction,
            (KIND_NODE_MODE_STUCK, "CRYPTO_DEGRADED") => C::Environment,
            (KIND_HELD_DOCUMENT, _) => C::OperatorAction,
            (KIND_PC_CLOCK_UNVERIFIED, _) => C::Environment,
            _ => C::OurDefect,
        },
        Source::Ledger => C::OurDefect,
        Source::Process => match kind {
            KIND_UNCLEAN_STOP => C::Environment,
            _ => C::OurDefect,
        },
        Source::Crash => C::OurDefect,
        Source::Log => match kind {
            KIND_LOG_WARN if ENVIRONMENT_LOG_TARGETS.iter().any(|t| code.contains(t)) => {
                C::Environment
            }
            _ => C::OurDefect,
        },
        Source::Companion => match kind {
            KIND_COMPANION_STALE => C::Environment,
            _ => C::OurDefect,
        },
        Source::Resource => match kind {
            KIND_DISK_LOW => C::Environment,
            _ => C::OurDefect,
        },
        Source::User => C::OperatorAction,
    }
}

/// An excise warning (`runtime::ingress::convert::ExciseWarningKind`) in words, naming the
/// heading of the goods code it was seen on (`code`; empty — a code without four digits).
fn excise_warning_explanation(kind: &str, code: &str) -> Option<String> {
    const ISSUED: &str = "Попередження, чек видано";
    let goods = if code.is_empty() {
        "з кодом УКТ ЗЕД без чотирьох цифр".to_string()
    } else {
        format!("«код {code}…»")
    };
    Some(match kind {
        "INGRESS_EXCISE_WARNING_SPIRITS_NO_STAMP" => format!(
            "{ISSUED}: рядок {goods} без акцизної марки на касі, що продає лише цілими пляшками. \
             Перевірте, чи сканується марка кожної пляшки."
        ),
        "INGRESS_EXCISE_WARNING_ORDINARY_GROUP" => format!(
            "{ISSUED}: рядок {goods} схожий на підакцизний товар, але проданий не в акцизній \
             податковій групі, а продаж підакцизних товарів на цій касі не дозволено. Це не \
             відмова: вино без додавання спирту (код 2204…) продають без ліцензії. Перевірте \
             податкову групу товару і чи потрібна ліцензія."
        ),
        "INGRESS_EXCISE_WARNING_ORDINARY_CODE" => format!(
            "{ISSUED}: рядок {goods} в акцизній податковій групі, але код не схожий на \
             підакцизний товар (пиво, вино, сидр, спирт, тютюн). Перевірте податкову групу і код \
             УКТ ЗЕД товару."
        ),
        _ => return None,
    })
}

/// An excise refusal (`runtime::ingress::convert`) in words, by its code — one sentence for the
/// refusal counted at the answer and for its audit row, which both carry the code (no other
/// source carries such a code).
fn excise_refusal_explanation(code: &str) -> Option<&'static str> {
    Some(match code {
        "EXCISE_SALE_NOT_ALLOWED" => {
            "Відмова, чек не видано: товар в акцизній податковій групі, а продаж підакцизних \
             товарів на цій касі не дозволено. Якщо фіскальний номер каси внесено до ліцензії, \
             увімкніть дозвіл у налаштуваннях каси; інакше перевірте податкову групу товару в \
             довіднику касової програми."
        }
        "EXCISE_UKTZED_REQUIRED" => {
            "Відмова, чек не видано: товар в акцизній податковій групі без коду УКТ ЗЕД. Додайте \
             код УКТ ЗЕД товару в довіднику касової програми."
        }
        "EXCISE_STAMP_INVALID" => {
            "Відмова, чек не видано: акцизна марка не з 4 латинських великих літер і 6 цифр. \
             Перевірте сканер (розкладка, регістр) або введення марки."
        }
        "EXCISE_STAMP_REPEATED" => {
            "Відмова, чек не видано: та сама акцизна марка в чеку двічі. Марку сканують один раз."
        }
        "EXCISE_STAMP_COUNT_MISMATCH" => {
            "Відмова, чек не видано: каса продає лише цілими пляшками, а марок у рядку не \
             стільки, скільки пляшок, або кількість не ціла. Якщо на точці наливають порціями, \
             вимкніть «продаж лише цілими пляшками» в налаштуваннях каси."
        }
        _ => return None,
    })
}

/// What a problem means, in plain Ukrainian (admin page and `prro admin problems`).
pub fn explain(source: Source, kind: &str, code: &str) -> String {
    if source == Source::Audit {
        if let Some(text) = excise_warning_explanation(kind, code) {
            return text;
        }
    }
    if let Some(text) = excise_refusal_explanation(code) {
        return text.to_string();
    }
    let specific: Option<&str> = match (source, kind) {
        (Source::Refusal, _) => Some(
            "Шлюз відмовив касовій програмі в запиті (код відмови вказано). Якщо відмов багато — \
             перевірте, що надсилає програма, або налаштування каси.",
        ),
        (Source::Dps, "STAGE_SEND_TRANSIENT_RETRY") => Some(
            "Документ не вдалося передати до податкової з першої спроби (мережа або сервер \
             податкової); шлюз повторить сам.",
        ),
        (Source::Dps, "STAGE_SEND_REJECTED") => Some(
            "Податкова не прийняла документ (код відповіді вказано). Ймовірна вада побудови \
             документа — повідомте розробника.",
        ),
        (Source::Dps, "STAGE_SEND_FN_NOT_REGISTERED") => Some(
            "Податкова каже, що каса або касир не зареєстровані. Перевірте реєстрацію каси та ключ \
             касира в Електронному кабінеті.",
        ),
        (Source::Dps, "STAGE_SEND_NODE_BLOCKED") => Some(
            "Вичерпано місячний ліміт роботи в офлайні (168 год): каса заблокована податковою.",
        ),
        (Source::Dps, "STAGE_SEND_OPERATOR_ESCALATION") => Some(
            "Податкова вимагає закрити попередню зміну (Z-звіт) — потрібна дія оператора.",
        ),
        (Source::Dps, _) => Some(
            "Податкова відповіла на документ помилкою (код відповіді вказано).",
        ),
        (Source::Watchdog, KIND_DOC_STUCK) => Some(
            "Документ надто довго в незавершеному стані (стан вказано в коді): його ніщо не \
             просуває. Подивіться «Обслуговування» каси.",
        ),
        (Source::Watchdog, KIND_NODE_MODE_STUCK) => Some(
            "Каса надто довго в режимі, що потребує уваги (режим вказано в коді). Подивіться \
             «Обслуговування» каси.",
        ),
        (Source::Watchdog, KIND_HELD_DOCUMENT) => Some(
            "Документ утримано до рішення оператора, і рішення досі немає. Подивіться \
             «Обслуговування» каси.",
        ),
        (Source::Watchdog, KIND_PC_CLOCK_UNVERIFIED) => Some(
            "Годинник комп'ютера не вдається звірити з податковою кілька разів поспіль.",
        ),
        (Source::Ledger, _) => Some(
            "Перевірка журналу документів знайшла порушення (вид указано в коді) — повідомте \
             розробника.",
        ),
        (Source::Process, KIND_UNCLEAN_STOP) => Some(
            "Шлюз попереднього разу зупинився не штатно: вимкнення живлення, примусове \
             завершення процесу або збій. Після запуску шлюз сам відновлює незавершене.",
        ),
        (Source::Process, KIND_FAILED_STOP) => Some(
            "Шлюз зупинився через збій однієї з власних фонових задач — повідомте розробника.",
        ),
        (Source::Audit, "PC_CLOCK_SKEWED") => Some(
            "Годинник комп'ютера розходиться з годинником податкової. Налаштуйте синхронізацію \
             часу Windows.",
        ),
        (Source::Audit, "SUPERVISOR_LOOP_DIED") => {
            Some("Фонова задача шлюзу аварійно завершилась — повідомте розробника.")
        }
        (Source::Audit, "OPERATOR_KEY_LOAD_FAILED") => Some(
            "Ключ касира не вдалося відкрити (файл, пароль або строк дії ключа).",
        ),
        (Source::Audit, "RETURN_ONLINE_PROBE_FAILED" | "SUPERVISOR_DPS_UNREACHABLE_AT_BOOT") => {
            Some("Податкова недоступна з цього комп'ютера (мережа).")
        }
        (Source::Audit, "ADMIN_UI_LOGIN_FAILED") => {
            Some("Невдала спроба входу в адмінку (неправильний PIN).")
        }
        (Source::Audit, KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT) => Some(
            "Звичайне оновлення програми кілька днів не знаходило моменту, коли всі зміни \
             закриті (поріг — [updates] escalate_after_days), і тепер встановлюється між \
             документами, як термінове. Версію вказано в коді (V0_2_5 — 0.2.5).",
        ),
        (Source::Audit, "BACKUP_ON_SAME_DEVICE") => Some(
            "Копії бази даних лежать на тому самому диску, що й сама база: відмова одного диска \
             знищить і базу, і копії. Вкажіть для копій теку на іншому диску (налаштування \
             [backup] dir).",
        ),
        _ => None,
    };
    let _ = code;
    match specific {
        Some(text) => text.to_string(),
        None => {
            let class = classify(source, kind, code);
            match class {
                ProblemClass::OurDefect => format!(
                    "Подія журналу «{kind}»: шлюз не знає її як очікувану — можлива вада, \
                     повідомте розробника."
                ),
                ProblemClass::OperatorAction => {
                    format!("Подія журналу «{kind}»: потрібна дія оператора.")
                }
                other => format!("Подія журналу «{kind}» ({}).", other.title_uk()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A normal release that waited for a closed shift too long is ONE problem per release in
    /// the journal: its code (the version, `V0_2_5`) passes as a token, its class is the
    /// operator's (not our defect), and it is explained in words.
    #[test]
    fn a_release_that_waited_for_a_closed_shift_is_an_operator_matter_named_by_its_version() {
        assert_eq!(safe_code("V0_2_5"), Some("V0_2_5"));
        assert_eq!(
            classify(
                Source::Audit,
                KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT,
                "V0_2_5"
            ),
            ProblemClass::OperatorAction
        );
        let text = explain(
            Source::Audit,
            KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT,
            "V0_2_5",
        );
        assert!(text.contains("escalate_after_days"), "{text}");
        assert_ne!(
            fingerprint(
                Source::Audit,
                KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT,
                "V0_2_5"
            ),
            fingerprint(
                Source::Audit,
                KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT,
                "V0_2_6"
            ),
            "one problem per release"
        );
    }

    #[test]
    fn codes_pass_only_as_tokens() {
        assert_eq!(safe_code("-5"), Some("-5"));
        assert_eq!(safe_code("NO_OPEN_SHIFT"), Some("NO_OPEN_SHIFT"));
        assert_eq!(safe_code("4000000001"), None, "a fiscal number is no code");
        assert_eq!(safe_code("Молоко"), None);
        assert_eq!(safe_code("no shift"), None);
        assert_eq!(safe_code("12,50"), None);
    }

    /// The build's commit leaves the machine in every crash record and journal row: only a
    /// short alphanumeric token passes, anything else is withheld.
    #[test]
    fn a_build_commit_passes_only_as_a_short_alphanumeric_token() {
        assert!(safe_kind_like("0123456789abcdefABCDEF", 40), "a sha passes");
        assert!(safe_kind_like(&"a".repeat(40), 40), "exactly at the limit");
        assert!(!safe_kind_like("", 40), "empty is withheld");
        assert!(!safe_kind_like(&"a".repeat(41), 40), "too long is withheld");
        for unsafe_value in ["abc-def", "abc def", "abc\n", "Іван", "a/b", "a:b", "ключ"] {
            assert!(
                !safe_kind_like(unsafe_value, 40),
                "{unsafe_value:?} must be withheld"
            );
        }
    }

    /// A panic's or a log line's `file:line` leaves the machine at level 1: only a path token
    /// passes (its last 48 characters), anything with other characters is withheld whole.
    #[test]
    fn a_source_location_passes_only_as_a_path_token() {
        assert_eq!(
            safe_location("prro/src/telemetry/crash.rs:88").as_deref(),
            Some("prro/src/telemetry/crash.rs:88")
        );
        assert_eq!(
            safe_location(r"C:\b\src\x.rs:7").as_deref(),
            Some("C:/b/src/x.rs:7"),
            "a Windows path is kept with forward slashes"
        );
        let long = format!("{}/x.rs:1", "d".repeat(100));
        let kept = safe_location(&long).unwrap();
        assert_eq!(kept.len(), 48, "only the last 48 characters");
        assert!(kept.ends_with("/x.rs:1"));
        assert_eq!(safe_location(""), None, "empty is withheld");
        for unsafe_value in [
            "src/x.rs:1 password=Q",
            "C:/Users/Іван/x.rs:3",
            "x.rs:1\nnext",
            "<script>",
            "a.rs:1;rm",
        ] {
            assert_eq!(
                safe_location(unsafe_value),
                None,
                "{unsafe_value:?} must be withheld"
            );
        }
    }

    /// A dependency's log line keeps its fingerprint across a toolchain or dependency bump: the
    /// registry directory and the version leave the location; our own paths stay as they are.
    #[test]
    fn a_dependency_location_loses_its_registry_directory_and_version() {
        let linux = "/home/b/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/\
                     sqlx-core-0.8.6/src/logger.rs:125";
        let windows = r"C:\Users\b\.cargo\registry\src\index.crates.io-6f17d22bba15001f\sqlx-core-0.8.7\src\logger.rs:125";
        for path in [linux, windows] {
            assert_eq!(
                safe_location(path).as_deref(),
                Some("sqlx-core/src/logger.rs:125"),
                "{path}"
            );
        }
        assert_eq!(
            fingerprint(Source::Log, KIND_LOG_WARN, &safe_location(linux).unwrap()),
            fingerprint(Source::Log, KIND_LOG_WARN, &safe_location(windows).unwrap()),
            "another registry directory and another version: the same problem"
        );
        for (package, name) in [
            ("x25519-dalek-2.0.1", "x25519-dalek"),
            ("hyper-util-0.1.10", "hyper-util"),
            ("windows_x86_64_gnu-0.52.6", "windows_x86_64_gnu"),
            ("foo-1.0.0-rc.1", "foo"),
            ("bar-2d-3.4.5+build.7", "bar-2d"),
            ("no-version-here", "no-version-here"),
        ] {
            let path = format!("/c/registry/src/index-1/{package}/src/lib.rs:3");
            assert_eq!(
                dependency_relative(&path),
                Some(format!("{name}/src/lib.rs:3")),
                "{package}"
            );
        }
        // A path that begins at the registry; one without a package folder is not a
        // dependency's path; neither is one whose `registry/src/` is part of a longer name.
        assert_eq!(
            dependency_relative("registry/src/i-1/serde-1.0.200/src/de.rs:7").as_deref(),
            Some("serde/src/de.rs:7")
        );
        for not_a_dependency in [
            "/c/registry/src/i-1//src/x.rs:1",
            "/c/registry/src/i-1/serde-1.0.200/",
            "/c/myregistry/src/i-1/serde-1.0.200/src/de.rs:7",
        ] {
            assert_eq!(
                dependency_relative(not_a_dependency),
                None,
                "{not_a_dependency}"
            );
        }
        for ours in [
            "prro/src/telemetry/crash.rs:88",
            "prro/src/runtime/registry_reload.rs:150",
            "src/registry/srcx.rs:1",
        ] {
            assert_eq!(dependency_relative(ours), None, "{ours}");
            assert_eq!(safe_location(ours).as_deref(), Some(ours), "{ours}");
        }
        // A dependency path under a user folder with non-ASCII letters now passes: only the
        // crate's own part is kept.
        assert_eq!(
            safe_location("C:/Users/Іван/.cargo/registry/src/i-1/tokio-1.40.0/src/x.rs:9")
                .as_deref(),
            Some("tokio/src/x.rs:9")
        );
    }

    /// The cashier-roles refresh warns when the tax service does not answer: the surroundings,
    /// not us. Its ERROR lines (none today) would stay ours.
    #[test]
    fn the_cashier_roles_refresh_warning_is_the_environment() {
        let at = "prro/src/runtime/cashier_roles_refresh.rs:99";
        assert_eq!(
            classify(Source::Log, KIND_LOG_WARN, at),
            ProblemClass::Environment
        );
        assert_eq!(
            classify(Source::Log, KIND_LOG_ERROR, at),
            ProblemClass::OurDefect
        );
    }

    #[test]
    fn the_fingerprint_names_no_register() {
        let a = fingerprint(Source::Audit, "X", "1");
        assert_eq!(a.len(), 16);
        assert_eq!(a, fingerprint(Source::Audit, "X", "1"));
        assert_ne!(a, fingerprint(Source::Dps, "X", "1"));
    }

    /// Operator decision 2026-12-16 — the excise warnings: the operator acts; the explanation
    /// names the code's heading, or says the code has no four digits.
    #[test]
    fn an_excise_warning_is_the_operators_and_names_its_code_heading() {
        use crate::runtime::ingress::convert::ExciseWarningKind;
        for kind in ExciseWarningKind::ALL {
            let event = kind.audit_event();
            assert_eq!(
                classify(Source::Audit, event, "2208"),
                ProblemClass::OperatorAction,
                "{event}"
            );
            let named = explain(Source::Audit, event, "2208");
            assert!(
                named.starts_with("Попередження, чек видано: рядок «код 2208…»"),
                "{named}"
            );
            let short = explain(Source::Audit, event, "");
            assert!(
                short.contains("рядок з кодом УКТ ЗЕД без чотирьох цифр")
                    && !short.contains("«код"),
                "{short}"
            );
        }
        assert!(explain(
            Source::Audit,
            ExciseWarningKind::ExciseLookingInOrdinaryGroup.audit_event(),
            "2203"
        )
        .contains("вино без додавання спирту (код 2204…) продають без ліцензії"));
    }

    #[test]
    fn unknown_is_our_defect() {
        assert_eq!(
            classify(Source::Audit, "SOMETHING_NEW", ""),
            ProblemClass::OurDefect
        );
        assert_eq!(
            classify(Source::Refusal, "X", "WHAT"),
            ProblemClass::OurDefect
        );
        assert_eq!(
            classify(Source::Dps, "STAGE_SEND_REJECTED", "-5"),
            ProblemClass::OurDefect
        );
    }
}
