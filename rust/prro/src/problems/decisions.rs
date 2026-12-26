//! What each audit kind and each refusal code IS — the ONE table of decisions the journal's class
//! ([`super::classify`]), its sentence ([`super::explain`]) and the audit log's sentinel read.
//!
//! **The rule for leaving "ours"**: a kind gets one of the four outside classes only when the path
//! that writes it is entered by an outside cause ALONE — the link, the tax service's answer, a
//! person's action or mistake, a setting. A kind written for several causes, one of them ours, is
//! [`Decision::Undecided`]. When not sure — undecided, never a guess.
//!
//! A kind that is not here is "our defect" (fail closed), and under `test-support` the audit log
//! refuses to write it at Warning or above ([`is_decided`]): a new row is decided in the change
//! that adds it.

use super::{ProblemClass, KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT};
use crate::services::offline_sync::offline_code_replenish::EVENT_CODES_REQUEST_NOT_SENT;
use crate::services::reconciliation::boot_phase::SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT;
use crate::services::reconciliation::tax_answer_rows;

/// What was decided about a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// This PC's surroundings: the network, the clock, the key, the power.
    Environment,
    /// The tax service refused, failed or answers late.
    TaxService,
    /// A person has to act, acted, or made a mistake; or a setting did.
    OperatorAction,
    /// The till program sends something the gateway does not take.
    KnownDifference,
    /// Something that ended well, or a second row of an event another row carries: it stays in the
    /// audit log and is not journaled.
    NotAProblem,
    /// Decided: a state the code should never meet.
    Ours,
    /// Nobody could tell yet: behaves as [`Self::Ours`]. The number of these only goes down.
    Undecided,
}

impl Decision {
    /// The journal's class; `None` — not journaled.
    pub fn class(self) -> Option<ProblemClass> {
        Some(match self {
            Self::Environment => ProblemClass::Environment,
            Self::TaxService => ProblemClass::TaxService,
            Self::OperatorAction => ProblemClass::OperatorAction,
            Self::KnownDifference => ProblemClass::KnownDifference,
            Self::Ours | Self::Undecided => ProblemClass::OurDefect,
            Self::NotAProblem => return None,
        })
    }
}

/// How a kind is decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    Always(Decision),
    /// The row's code tells one case apart.
    ForCode {
        code: &'static str,
        then: Decision,
        otherwise: Decision,
    },
    /// The row's code is a refusal's: decided as that refusal ([`REFUSALS`]).
    AsTheRefusal,
}

/// An audit kind, its decision, and what it means in plain Ukrainian — what happened, and what to
/// do or that nothing is to be done (`""` — a kind that needs no sentence of its own).
#[derive(Debug, Clone, Copy)]
pub struct AuditKind {
    pub kind: &'static str,
    pub rule: Rule,
    pub says: &'static str,
}

const fn kind(kind: &'static str, decision: Decision, says: &'static str) -> AuditKind {
    AuditKind {
        kind,
        rule: Rule::Always(decision),
        says,
    }
}

const fn environment(name: &'static str, says: &'static str) -> AuditKind {
    kind(name, Decision::Environment, says)
}

const fn tax_service(name: &'static str, says: &'static str) -> AuditKind {
    kind(name, Decision::TaxService, says)
}

const fn operator(name: &'static str, says: &'static str) -> AuditKind {
    kind(name, Decision::OperatorAction, says)
}

/// The decision on an audit row of `kind` with `code`; `None` — the table does not know the kind.
pub fn audit(kind: &str, code: &str) -> Option<Decision> {
    AUDIT
        .iter()
        .find(|k| k.kind == kind)
        .map(|k| match k.rule {
            Rule::Always(decision) => decision,
            Rule::ForCode {
                code: told, then, ..
            } if told == code => then,
            Rule::ForCode { otherwise, .. } => otherwise,
            Rule::AsTheRefusal => refusal(code).unwrap_or(Decision::Undecided),
        })
}

/// The sentence of an audit row of `kind` with `code`, when it has one of its own.
pub fn sentence(kind: &str, code: &str) -> Option<&'static str> {
    let k = AUDIT.iter().find(|k| k.kind == kind)?;
    let of_another_case = matches!(k.rule, Rule::ForCode { code: told, .. } if told != code);
    (!of_another_case && !k.says.is_empty()).then_some(k.says)
}

/// The decision on a refusal answered with `code`; `None` — the table does not know the code.
pub fn refusal(code: &str) -> Option<Decision> {
    REFUSALS
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(_, decision)| *decision)
}

/// Whether an audit row of `kind` at Warning or above has been decided: it is in [`AUDIT`], or it
/// is one of the send stage's ([`SEND_STAGE`]).
pub fn is_decided(kind: &str) -> bool {
    AUDIT.iter().any(|k| k.kind == kind) || SEND_STAGE.contains(&kind)
}

/// The send stage's kinds at Warning and above: the journal reads them as the tax service's
/// answers, their class is by the answer's code (`super::classify`, `Source::Dps`).
pub const SEND_STAGE: [&str; 10] = [
    "STAGE_SEND_TRANSIENT_RETRY",
    "STAGE_SEND_REJECTED",
    "STAGE_SEND_FN_NOT_REGISTERED",
    "STAGE_SEND_WRAPPER_BUG",
    "STAGE_SEND_FISCAL_ID_MISMATCH",
    "STAGE_SEND_DECODE_UNKNOWN",
    "STAGE_SEND_PROBE_REQUIRED",
    "STAGE_SEND_NODE_BLOCKED",
    "STAGE_SEND_OPERATOR_ESCALATION",
    "STAGE_SEND_MAC_HASH_MISMATCH",
];

/// Every audit kind written at Warning or above, decided.
pub const AUDIT: &[AuditKind] = &[
    // ── the surroundings ─────────────────────────────────────────────────────────────────────
    environment(
        "PC_CLOCK_SKEWED",
        "Годинник комп'ютера розходиться з годинником податкової. Налаштуйте синхронізацію часу \
         Windows.",
    ),
    environment(
        "RETURN_ONLINE_PROBE_FAILED",
        "Податкова недоступна з цього комп'ютера (мережа).",
    ),
    environment(
        "SUPERVISOR_DPS_UNREACHABLE_AT_BOOT",
        "Податкова недоступна з цього комп'ютера (мережа).",
    ),
    // No connection to ask for codes over: the request was not sent.
    environment(
        EVENT_CODES_REQUEST_NOT_SENT,
        "Запит офлайн-кодів не надіслано: немає зв'язку з податковою. Коди можна запитати, коли \
         зв'язок з'явиться.",
    ),
    environment(
        "OPERATOR_KEY_LOAD_FAILED",
        "Ключ касира не вдалося відкрити (файл, пароль або строк дії ключа).",
    ),
    environment(
        "RETURN_ONLINE_PROBE_FN_SKIPPED_NO_SIGNER",
        "Шлюз не може перевірити, чи час повертати касу онлайн: ключ касира не завантажено. \
         Перевірте файл, пароль і строк дії ключа.",
    ),
    // ── the tax service ──────────────────────────────────────────────────────────────────────
    tax_service(
        "KVT2_CONFIRM_HOLD",
        "Податкова ще не підтвердила документ. Шлюз питає далі сам; нічого робити не треба.",
    ),
    tax_service(
        "KVT2_CONFIRM_PROLONGED_HOLD",
        "Податкова довго не підтверджує документ. Шлюз питає далі сам; якщо це триває, подивіться \
         «Обслуговування» каси.",
    ),
    // The tax service names an older document of ours as its latest, or none at all: it answers
    // late.
    tax_service(
        SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT,
        "Податкова відповідає із запізненням: переданий документ уже 15 хвилин чекає \
         підтвердження. Шлюз питає далі сам; нічого робити не треба.",
    ),
    tax_service(
        "TIP_GUARD_DEFERRED_ANSWER_BEHIND",
        "Під час запуску податкова назвала старіший документ цієї каси: її відповідь запізнюється. \
         Касу не заблоковано; нічого робити не треба.",
    ),
    tax_service(
        "TIP_GUARD_DEFERRED_EMPTY_ANSWER",
        "Під час запуску податкова не назвала жодного документа цієї каси, хоча раніше їх \
         приймала. Касу не заблоковано; нічого робити не треба.",
    ),
    // Its check has one document's id and another's content.
    tax_service(
        tax_answer_rows::DISAGREEMENT_EVENT,
        "Відповідь податкової суперечлива: номер одного документа, а вміст іншого. Якщо це \
         повторюється, повідомте розробника.",
    ),
    // Asked about a document it had just taken, the tax service held none.
    tax_service(
        "INLINE_CONFIRM_EMPTY_ANSWER",
        "Податкова щойно прийняла документ, але на запитання про нього не назвала жодного. \
         Документ видано, шлюз запитає ще раз сам; нічого робити не треба.",
    ),
    // It refused the question about its latest check.
    tax_service(
        tax_answer_rows::QUESTION_REFUSED_EVENT,
        "Податкова відмовила у відповіді про останній документ каси. Якщо це повторюється, \
         перевірте реєстрацію каси й касира в Електронному кабінеті.",
    ),
    // ── a person ─────────────────────────────────────────────────────────────────────────────
    // The tax service holds a document of ours that waits for a person's recheck, or that a person
    // ruled "not accepted": a person goes on from here.
    operator(
        "TIP_GUARD_DEFERRED_UNDECIDED_DOCUMENT",
        "Під час запуску податкова назвала документ, що чекає рішення людини. Касу не \
         заблоковано. Перевірте цей документ у «Обслуговуванні» каси.",
    ),
    operator(
        tax_answer_rows::RULED_OUT_DOCUMENT_EVENT,
        "Податкова має документ, щодо якого записано рішення «не прийнято». Подивіться \
         «Обслуговування» каси.",
    ),
    operator(
        "SUPERVISOR_ENVIRONMENT_MISMATCH",
        "Режим каси (тестова чи робоча) не відповідає адресі податкової, на яку вона налаштована. \
         Виправте налаштування каси.",
    ),
    operator(
        "HOT_ADD_ENVIRONMENT_MISMATCH",
        "Додану касу не підключено: її режим (тестова чи робоча) не відповідає адресі податкової. \
         Виправте налаштування каси.",
    ),
    operator(
        "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART",
        "Касу додано, але працювати вона почне після перезапуску служби. Перезапустіть службу \
         шлюзу.",
    ),
    operator(
        "REGISTRY_RELOAD_DEFERRED_SHIFT_OPEN",
        "Ключ або основного касира каси змінено, поки касова зміна не закрита. Новий ключ чи касир \
         діятиме після Z-звіту; нічого робити не треба.",
    ),
    operator(
        "REGISTRY_RELOAD_KEPT_OLD_BINDING",
        "Ключ основного касира більше не відкривається, каса працює з попереднім. Перевірте файл, \
         пароль і строк дії ключа.",
    ),
    operator(
        "INGRESS_LISTENER_FN_NOT_PROVISIONED",
        "Адресу для касової програми налаштовано на касу, якої в шлюзі ще немає. Додайте касу або \
         приберіть цю адресу.",
    ),
    operator(
        "REGISTER_HAS_NO_LISTENER",
        "Каса не має адреси для касової програми, тому документи через неї не видати. Додайте \
         адресу в налаштуваннях каси.",
    ),
    // A page-made listener's port is taken by another program, or clashes with the file.
    operator(
        crate::runtime::page_listeners::NOT_SERVING_EVENT,
        "Адреса каси для касової програми не працює: порт зайнято іншою програмою або його вже \
         названо у файлі налаштувань. Звільніть порт або вкажіть інший.",
    ),
    operator(
        "CONFIG_KEY_DEPRECATED_IGNORED",
        "У файлі налаштувань є параметр, який шлюз більше не використовує. Його можна прибрати; на \
         роботу це не впливає.",
    ),
    operator(
        "NODE_STATE_BOOT_STOP_MODE_PRESERVED",
        "Шлюз запущено, а касу було зупинено ще до цього; вона лишається зупиненою. Причина й дії \
         — в «Обслуговуванні» каси.",
    ),
    operator(
        "OFFLINE_DRAIN_FN_STOP_MODE",
        "Касу зупинено: податкова надто довго не підтверджує переданий офлайн-документ. \
         Подивіться «Обслуговування» каси.",
    ),
    operator(
        "ADMIN_UI_LOGIN_FAILED",
        "Невдала спроба входу в адмінку (неправильний PIN).",
    ),
    operator(
        "ADMIN_OPERATOR_REGISTRATION_FAILED",
        "Касира не додано до каси. Найчастіше він уже є на цій касі: перевірте список касирів.",
    ),
    operator(
        "SHIFT_SENIOR_CLOSE_REFUSED",
        "Старшому касиру відмовлено закрити зміну. Перевірте, чи має він роль старшого касира і в \
         якому стані зміна.",
    ),
    operator(
        "SHIFT_RELEASE_REFUSED",
        "Зупинену зміну не звільнено: не виконано одну з умов. Подивіться «Обслуговування» каси.",
    ),
    operator(
        "SHIFT_FORCE_SEAM_REFUSED",
        "Примусову зміну стану зміни відхилено. Подивіться стан зміни в «Обслуговуванні» каси.",
    ),
    operator(
        "OPERATOR_ORPHAN_FN",
        "Касира записано на касу, якої немає в налаштуваннях шлюзу. Додайте касу або вилучіть \
         касира.",
    ),
    // The gateway used up its attempts at a request of its own
    // (`services::write_path::internal_attempts`): a person goes on from here.
    operator(
        "AUTO_Z_ATTEMPTS_EXHAUSTED",
        "Автоматичний Z-звіт не вдався після кількох спроб, більше шлюз не пробує. Закрийте зміну \
         Z-звітом вручну.",
    ),
    operator(
        "OFFLINE_BEGIN_ATTEMPTS_EXHAUSTED",
        "Офлайн-сесію не вдалося почати після кількох спроб: офлайн-продажі неможливі. Подивіться \
         «Обслуговування» каси.",
    ),
    // The excise warnings of a receipt that was issued (`runtime::ingress::convert::
    // ExciseWarningKind`): the operator checks the goods' code, group or stamps. Their sentences
    // name the goods code (`super::excise_warning_explanation`).
    operator("INGRESS_EXCISE_WARNING_SPIRITS_NO_STAMP", ""),
    operator("INGRESS_EXCISE_WARNING_ORDINARY_GROUP", ""),
    operator("INGRESS_EXCISE_WARNING_ORDINARY_CODE", ""),
    // The audit rows of the excise refusals (`runtime::ingress::handler`, code = the refusal's
    // code): the shop's catalogue or the register's settings need attention. A code the sentences
    // by code (`super::excise_refusal_explanation`) know is explained by them.
    operator(
        "INGRESS_EXCISE_REFUSED",
        "Відмова, чек не видано: товар в акцизній податковій групі. Перевірте дозвіл на продаж у \
         налаштуваннях каси і код УКТ ЗЕД товару.",
    ),
    operator(
        "INGRESS_EXCISE_STAMP_REFUSED",
        "Відмова, чек не видано: акцизні марки в чеку неправильні. Перевірте марки кожної пляшки.",
    ),
    // A normal release found no moment with every shift closed for days and installs between
    // documents from then on (code = its version, `V<major>_<minor>_<patch>`): the shifts of this
    // shop are never all closed — worth knowing, not a defect.
    operator(
        KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT,
        "Звичайне оновлення програми кілька днів не знаходило моменту, коли всі зміни закриті \
         (поріг — [updates] escalate_after_days), і тепер встановлюється між документами, як \
         термінове. Версію вказано в коді (V0_2_5 — 0.2.5).",
    ),
    // The backup folder is on the disk of the live database (the default folder is): advice about
    // the installation, not a defect.
    operator(
        "BACKUP_ON_SAME_DEVICE",
        "Копії бази даних лежать на тому самому диску, що й сама база: відмова одного диска \
         знищить і базу, і копії. Вкажіть для копій теку на іншому диску (налаштування [backup] \
         dir).",
    ),
    // ── ours, decided ────────────────────────────────────────────────────────────────────────
    kind(
        "SUPERVISOR_LOOP_DIED",
        Decision::Ours,
        "Фонова задача шлюзу аварійно завершилась — повідомте розробника.",
    ),
];

/// Every code a request can be refused with, decided. (A refusal's sentence is one for all of
/// them, `super::explain`.)
pub const REFUSALS: &[(&str, Decision)] = &[
    ("NO_OPEN_SHIFT", Decision::OperatorAction),
    ("SHIFT_ALREADY_OPEN", Decision::OperatorAction),
    ("SHIFT_IN_ERROR", Decision::OperatorAction),
    ("FN_NOT_PROVISIONED", Decision::OperatorAction),
    ("NODE_BLOCKED", Decision::OperatorAction),
    ("NODE_STOP_MODE", Decision::OperatorAction),
    // The excise refusals (`runtime::ingress::convert`): the shop's catalogue or the register's
    // settings need attention.
    ("EXCISE_SALE_NOT_ALLOWED", Decision::OperatorAction),
    ("EXCISE_UKTZED_REQUIRED", Decision::OperatorAction),
    ("EXCISE_STAMP_INVALID", Decision::OperatorAction),
    ("EXCISE_STAMP_REPEATED", Decision::OperatorAction),
    ("EXCISE_STAMP_COUNT_MISMATCH", Decision::OperatorAction),
    ("FISCAL_REJECTED", Decision::TaxService),
    ("READ_ONLY_COMMAND", Decision::KnownDifference),
    ("UNSUPPORTED_COMMAND", Decision::KnownDifference),
    ("UNSUPPORTED_COMMAND_TYPE", Decision::KnownDifference),
    ("FN_MISMATCH", Decision::KnownDifference),
    ("SCHEMA_VERSION_MISMATCH", Decision::KnownDifference),
    ("IDEMPOTENCY_CONFLICT", Decision::KnownDifference),
    ("RAW_FRAMES_UNSUPPORTED", Decision::KnownDifference),
    ("EMPTY_GOODS", Decision::KnownDifference),
    (
        "SECONDARY_TAX_REQUIRES_DUAL_MODE",
        Decision::KnownDifference,
    ),
    ("MISSING_ITEM_CODE", Decision::KnownDifference),
    ("ZERO_QUANTITY_LINE", Decision::KnownDifference),
    ("VALUE_OVERFLOW", Decision::KnownDifference),
    ("MISSING_PAYMENT_METHOD", Decision::KnownDifference),
    ("PAYMENT_FORM_INDEX_INVALID", Decision::KnownDifference),
    ("INACTIVE_PAYMENT_METHOD", Decision::KnownDifference),
    ("PAYMENT_SLOT_KIND_MISMATCH", Decision::KnownDifference),
    ("ACQUIRER_SLIP_ON_CASH", Decision::KnownDifference),
    ("ACQUIRER_SLIP_FORM_MISMATCH", Decision::KnownDifference),
    (
        "RETURN_CHECK_NUMBER_NOT_SUPPORTED",
        Decision::KnownDifference,
    ),
    ("TAX_GROUP_NOT_ALLOWED", Decision::KnownDifference),
    ("RETURN_CHECK_NUMBER_INVALID", Decision::KnownDifference),
];
