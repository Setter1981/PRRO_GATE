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
use crate::services::deregistered;
use crate::services::offline_sync::offline_code_replenish::EVENT_CODES_REQUEST_NOT_SENT;
use crate::services::reconciliation::boot_phase::SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT;
use crate::services::reconciliation::tax_answer_rows;
use crate::services::registration_check;
use crate::update::second_signature;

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
    /// The row's code tells one case apart: any of `codes`.
    ForCode {
        codes: &'static [&'static str],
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

const fn not_a_problem(name: &'static str) -> AuditKind {
    kind(name, Decision::NotAProblem, "")
}

const fn ours(name: &'static str) -> AuditKind {
    kind(name, Decision::Ours, "")
}

const fn undecided(name: &'static str) -> AuditKind {
    kind(name, Decision::Undecided, "")
}

/// The decision on an audit row of `kind` with `code`; `None` — the table does not know the kind.
pub fn audit(kind: &str, code: &str) -> Option<Decision> {
    AUDIT.iter().find(|k| k.kind == kind).map(|k| match k.rule {
        Rule::Always(decision) => decision,
        Rule::ForCode { codes, then, .. } if codes.contains(&code) => then,
        Rule::ForCode { otherwise, .. } => otherwise,
        Rule::AsTheRefusal => refusal(code).unwrap_or(Decision::Undecided),
    })
}

/// The sentence of an audit row of `kind` with `code`, when it has one of its own.
pub fn sentence(kind: &str, code: &str) -> Option<&'static str> {
    let k = AUDIT.iter().find(|k| k.kind == kind)?;
    let of_another_case = matches!(k.rule, Rule::ForCode { codes, .. } if !codes.contains(&code));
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
        "FIREWALL_RULE_NOT_SET",
        "Правило брандмауера Windows для порту слухача не змінено. Команду, яку адміністратор \
         виконує вручну, показано на сторінці «Налаштування» каси, розділ «Доступ з мережі».",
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
        "OFFLINE_SESSION_END_NOT_SIGNED",
        "Ключ касира не підписав завершення офлайн-сесії: каса не повернеться онлайн, доки ключ не \
         запрацює. Перевірте ключ касира і натисніть «Передати ще раз» в «Обслуговуванні» каси.",
    ),
    environment(
        "RETURN_ONLINE_PROBE_FN_SKIPPED_NO_SIGNER",
        "Шлюз не може перевірити, чи час повертати касу онлайн: ключ касира не завантажено. \
         Перевірте файл, пароль і строк дії ключа.",
    ),
    environment(
        "TIP_GUARD_PROBE_DEFERRED",
        "Під час запуску не вдалося запитати податкову про останній документ каси. Касу не \
         заблоковано, перевірка повториться при наступному запуску; нічого робити не треба.",
    ),
    environment(
        "BOOT_SENT_PROBE_DEFERRED",
        "Не вдалося запитати податкову про переданий документ. Шлюз запитає ще раз сам; нічого \
         робити не треба.",
    ),
    environment(
        "AUTO_GO_OFFLINE",
        "Зв'язку з податковою немає або вона каже, що касу не зареєстровано: каса сама перейшла в \
         офлайн і продає далі. Коли податкова відповість як слід, шлюз поверне її онлайн сам; \
         нічого робити не треба.",
    ),
    environment(
        "SEND_NEVER_LEFT_ABORTED",
        "Документ не вийшов з комп'ютера: зв'язку з податковою не було. Його не видано; шлюз \
         оформлює той самий запит офлайн або відмовляє касовій програмі. Нічого робити не треба.",
    ),
    environment(
        "OFFLINE_DRAIN_INTERRUPTED",
        "Під час передачі офлайн-документів зв'язок пропав або податкова відповіла, що касу не \
         зареєстровано. Каса знову продає офлайн, передача продовжиться сама; нічого робити не \
         треба.",
    ),
    environment(
        "OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ",
        "Офлайн-документи поки не передано: податкова не відповіла, який документ у неї останній. \
         Шлюз спробує ще раз сам; нічого робити не треба.",
    ),
    environment(
        "NODE_STATE_BOOT_OFFLINE_REFUSAL",
        "Шлюз запущено, коли каса ще передавала офлайн-документи. Передача продовжиться сама; \
         нічого робити не треба.",
    ),
    environment(
        "STAGE_ACQUIRE_GOING_ONLINE_REFUSED",
        "Запит відхилено: каса саме передає офлайн-документи й повертається онлайн. Повторіть \
         трохи згодом.",
    ),
    environment(
        "REGISTER_ADOPT_NOT_ASKED",
        "Касу не прийнято з податкової: податкова не відповіла. Повторіть, коли буде зв'язок.",
    ),
    environment(
        "INBOX_REAPER_STOPPED_BEFORE_DOCUMENT",
        "Запит касової програми обірвано зупинкою шлюзу ще до створення документа: нічого не \
         видано. Якщо чек потрібен, видайте його заново.",
    ),
    environment(
        "STAGE_ACQUIRE_CRYPTO_DEGRADED_REFUSED",
        "Запит відхилено: підпис на цій касі недоступний. Перевірте ключ касира.",
    ),
    environment(
        "NODE_STATE_BOOT_CRYPTO_DEGRADED_PRESERVED",
        "Шлюз запущено, а підпис на касі недоступний ще з попереднього разу. Перевірте ключ \
         касира.",
    ),
    environment(
        "WRITE_GATE_SIBLING_PENDING",
        "Запит відхилено: попередній документ каси ще в роботі. Повторіть за кілька секунд.",
    ),
    // One kind for several causes, told apart by the code: no link and no way offline is the
    // surroundings; the others are failures of our own ledger or of the offline lane.
    AuditKind {
        kind: "INLINE_SEND_NEVER_LEFT_REFUSED",
        rule: Rule::ForCode {
            codes: &["DPS_UNREACHABLE"],
            then: Decision::Environment,
            otherwise: Decision::Undecided,
        },
        says: "Чек не видано: зв'язку з податковою немає, а перейти в офлайн каса зараз не може. \
               Перевірте інтернет, а також чи дозволено офлайн і чи є офлайн-коди.",
    },
    // A release whose second signature is not published yet, or could not be fetched, waits, and
    // the next check asks again. A second signature that IS there and is not good (not a signature
    // file; no second key of the trust root) can only be made by whoever publishes the releases:
    // ours.
    AuditKind {
        kind: "UPDATE_SECOND_SIGNATURE",
        rule: Rule::ForCode {
            codes: &[
                second_signature::CODE_MISSING,
                second_signature::CODE_UNFETCHABLE,
            ],
            then: Decision::Environment,
            otherwise: Decision::Ours,
        },
        says: "Оновлення шлюзу чекає на другий підпис випуску: його ще не опубліковано або не \
               вдалося завантажити. Шлюз перевірить ще раз сам; нічого робити не треба.",
    },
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
    // The register is stopped only until the tax service says what became of a held document.
    tax_service(
        "STAGE_ACQUIRE_WAITS_TAX_SERVICE_REFUSED",
        "Запит відхилено: податкова ще не відповіла про попередній документ каси. Щойно відповість, \
         каса запрацює сама; нічого робити не треба.",
    ),
    // It says that it does not hold the register: online nothing is issued until it says it does.
    tax_service(
        deregistered::REGISTRATION_NOT_CONFIRMED,
        "Податкова відповіла, що касу не зареєстровано. Онлайн каса поки не видає чеків, але може \
         працювати офлайн; служба перепитує податкову сама. Перевірте реєстрацію каси в \
         Електронному кабінеті.",
    ),
    // The same answer about a register that was not selling anyway.
    tax_service(
        registration_check::SUSPECTED_OVER_STOP_EVENT,
        "Податкова відповіла, що касу не зареєстровано; каса вже була зупинена. Служба перепитає \
         сама; перевірте реєстрацію каси в Електронному кабінеті.",
    ),
    // The reading itself: one of the two rows above or the end of the register carries the event.
    not_a_problem(registration_check::READ_NOT_REGISTERED_EVENT),
    // The tax service no longer holds the register and a person confirmed it; the mode is final.
    tax_service(
        deregistered::REGISTER_DEREGISTERED,
        "Касу знято з обліку в податковій (підтвердила людина): жодного документа на ній більше не \
         буде. Зареєструйте нову касу; непередані документи цієї каси позначені на її сторінці.",
    ),
    tax_service(
        deregistered::REFUSED_EVENT,
        "Запит відхилено: касу знято з обліку в податковій. Касова програма має працювати на \
         новій касі.",
    ),
    tax_service(
        deregistered::REINSTALLED_EVENT,
        "Запис стану каси було втрачено; за журналом її знято з обліку в податковій, тож вона \
         лишається закритою. Повідомте підтримку: базу, схоже, пошкоджено.",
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
    tax_service(
        "OFFLINE_DRAIN_PARTIAL",
        "Передано ще не всі офлайн-документи: шлюз передає решту сам. Якщо це триває довго, \
         подивіться «Обслуговування» каси.",
    ),
    tax_service(
        "HELD_RESEND_INTENT",
        "Шлюз передає ще раз документ, відповідь на який загубилася. Нічого робити не треба.",
    ),
    tax_service(
        "HELD_RESEND_RESULT",
        "Документ, відповідь на який загубилася, передано ще раз, але його ще не прийнято. Якщо \
         він лишиться утриманим, подивіться «Обслуговування» каси.",
    ),
    // Two lost answers in a row: of a code request it processed, then of the receipt after it.
    tax_service(
        "HELD_REFUSED_BEHIND_OWN_REQUEST",
        "Чек, відповідь на який загубилася, податкова не зареєструвала: перед ним вона прийняла \
         запит офлайн-кодів цієї каси, відповідь на який теж загубилася. Каса знову працює; \
         пробийте чек ще раз.",
    ),
    tax_service(
        "HELD_TRANSIENT_PROBE",
        "Шлюз запитав податкову про документ, відповідь на який загубилася, і записав, що вона \
         сказала. Нічого робити не треба.",
    ),
    tax_service(
        "OFFLINE_CODES_REQUEST_AMBIGUOUS",
        "Відповідь податкової на запит офлайн-кодів загубилася. Шлюз з'ясує, чи запит прийнято, \
         сам; нічого робити не треба.",
    ),
    tax_service(
        "OFFLINE_CODES_REQUEST_REFUSED",
        "Податкова не видала офлайн-кодів (код відповіді вказано). Якщо це повторюється, перевірте \
         реєстрацію каси й касира в Електронному кабінеті.",
    ),
    tax_service(
        "OFFLINE_TAIL_RECHAINED",
        "Не передані ще офлайн-документи прив'язано до останнього запису податкової і підписано \
         знову; у чеках змінився лише контрольний хеш. Нічого робити не треба.",
    ),
    tax_service(
        "TIP_SUPERSEDED",
        "Податкова вже назвала пізніший документ цієї каси, а попередній ще чекає підтвердження. \
         Шлюз перевіряє його далі сам; нічого робити не треба.",
    ),
    tax_service(
        "BOOT_KVT1_HOLD_DEFERRED",
        "Документ передано, але податкова понад годину його не підтверджує. Якщо це триває понад \
         добу, подивіться «Обслуговування» каси.",
    ),
    tax_service(
        "BOOT_ER_PROBE_DEFERRED",
        "Не вдалося дізнатися в податкової про документ, передача якого не завершилась. Шлюз \
         запитає ще раз сам; нічого робити не треба.",
    ),
    tax_service(
        "CONVERGE_ER_PROBE_DEFERRED",
        "Не вдалося дізнатися в податкової про документ, передача якого не завершилась. Шлюз \
         запитає ще раз сам; нічого робити не треба.",
    ),
    tax_service(
        "CONVERGE_SUPERSEDED_SHIFT_HELD",
        "Документ зміни ще чекає підтвердження, а в податковій останній уже пізніший документ \
         каси. Шлюз перевіряє далі сам; нічого робити не треба.",
    ),
    tax_service(
        "Z_OVER_UNCONFIRMED_DOCUMENT",
        "Z-звіт видано, не чекаючи відповіді податкової щодо чеків зміни. Ці чеки в ньому \
         враховано; шлюз з'ясує їхню долю сам, нічого робити не треба.",
    ),
    tax_service(
        "AUTO_Z_QUIESCENCE_PENDING",
        "Автоматичний Z-звіт чекає, доки стане відомо, чи прийняла податкова чек зміни. Шлюз \
         спробує ще раз сам; нічого робити не треба.",
    ),
    tax_service(
        "INLINE_Z_QUIESCENCE_PENDING",
        "Z-звіт відхилено: ще не відомо, чи прийняла податкова чек зміни. Повторіть Z-звіт трохи \
         згодом.",
    ),
    tax_service(
        "SHIFT_BOOT_REFUSED_OPEN_RECOVERED",
        "Податкова відмовила у відкритті зміни, і під час запуску шлюз це врахував: зміну не \
         відкрито. Відкрийте її знову.",
    ),
    tax_service(
        "SHIFT_BOOT_REFUSED_CLOSE_REOPENED",
        "Податкова не прийняла Z-звіт, і під час запуску шлюз це врахував: зміна знову відкрита. \
         Повторіть Z-звіт.",
    ),
    tax_service(
        "INLINE_SEND_REJECT",
        "Податкова не прийняла документ: його не видано. Код відповіді — в сусідньому записі про \
         відповідь податкової.",
    ),
    tax_service(
        "INLINE_SHIFT_OPEN_REJECT",
        "Податкова відмовила у відкритті зміни. Код відповіді — в сусідньому записі про відповідь \
         податкової.",
    ),
    tax_service(
        "INLINE_Z_CLOSE_REJECT",
        "Податкова не прийняла Z-звіт. Код відповіді — в сусідньому записі про відповідь \
         податкової.",
    ),
    tax_service(
        "INLINE_Z_REFUSED_SHIFT_REOPENED",
        "Податкова не прийняла Z-звіт: зміна лишається відкритою. Повторіть Z-звіт.",
    ),
    tax_service(
        "INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED",
        "Податкова відмовила у відкритті зміни: зміну не відкрито. Відкрийте її знову, коли \
         усунете причину відмови.",
    ),
    // ── a person ─────────────────────────────────────────────────────────────────────────────
    operator(
        "AUTO_GO_OFFLINE_NOT_ENTERED",
        "Зв'язку з податковою немає або вона каже, що касу не зареєстровано, а перейти в офлайн \
         каса не може. Перевірте, чи відкрито зміну, чи дозволено офлайн, чи є офлайн-коди і чи \
         не вичерпано ліміт.",
    ),
    operator(
        "UPDATE_INSTALL_REFUSED_SECOND_SIGNATURE",
        "Оновлення не встановлено: випуск ще не має другого підпису. Встановити його можна, коли \
         підпис з'явиться.",
    ),
    operator(
        "REGISTER_ADOPT_REFUSED",
        "Касу не прийнято з податкової: не виконано одну з умов. Причину названо у відповіді на \
         цю дію та в журналі каси.",
    ),
    operator(
        "VAT_NUMBER_DIFFERS_FROM_TAX_SERVICE",
        "Податковий номер платника ПДВ у шапці каси не такий, як у податкової. Перевірте шапку \
         чека в налаштуваннях каси.",
    ),
    operator(
        "HOT_ADD_PREFLIGHT_FAILED",
        "Додану касу не підключено: її форми оплати не проходять перевірку. Виправте форми оплати \
         в налаштуваннях каси.",
    ),
    operator(
        "CASHIER_KEY_SWITCH_FAILED",
        "Не вдалося перейти на новий ключ касира, працює попередній. Перевірте файл, пароль і \
         строк дії нового ключа.",
    ),
    operator(
        "ADMIN_UI_LOCKED",
        "Вхід в адмінку заблоковано на 5 хвилин: забагато неправильних PIN. Зачекайте і введіть \
         правильний PIN.",
    ),
    operator(
        "CONTROL_CHANNEL_REFUSED",
        "Відхилено запит до службового каналу керування: неправильний ключ, адреса або вміст. Якщо \
         команду давали не ви, з'ясуйте, яка програма звертається до шлюзу.",
    ),
    // A program without a key, a web page that is not listed, or a scan of the network.
    operator(
        crate::runtime::ingress::callers::REFUSED_EVENT,
        "Каса відхилила запит: програма не має ключа доступу або її ключ не діє, чи запит надіслала \
         вебсторінка, якої немає в списку дозволених. Чек не видано. Якщо це ваша програма, дайте їй \
         ключ каси; якщо ні, з'ясуйте, хто звертається до шлюзу (адресу вказано).",
    ),
    operator(
        "RETURN_ONLINE_PROBE_INTERVAL_CLAMPED",
        "Параметр «як часто перевіряти повернення онлайн» поза дозволеними межами:шлюз узяв \
         найближче дозволене значення. Виправте його у файлі налаштувань.",
    ),
    operator(
        "COLLECTOR_OFFLINE_WISH_REFUSED",
        "Віддалену команду про офлайн не виконано: її не дозволяють налаштування або стан каси. \
         Нічого робити не треба.",
    ),
    operator(
        "OFFLINE_SESSION_36H_PASSED_LIMIT_LIFTED",
        "Офлайн-сесія триває понад 36 годин. Продажі дозволено, бо в налаштуваннях ліміт знято \
         (воєнний або надзвичайний стан).",
    ),
    operator(
        "OFFLINE_MONTH_168H_PASSED_LIMIT_LIFTED",
        "Офлайн за місяць триває понад 168 годин. Продажі дозволено, бо в налаштуваннях ліміт \
         знято (воєнний або надзвичайний стан).",
    ),
    operator(
        "HELD_NEEDS_A_PERSON",
        "Документ утримано, і вирішити щодо нього сам шлюз не може. Рішення — в «Обслуговуванні» \
         каси.",
    ),
    operator(
        "OFFLINE_CODES_POOL_CANNOT_BE_FILLED",
        "Запас офлайн-кодів не наповнити до заданого розміру: частину кодів зайнято документами, \
         яких податкова вже не отримає. Зменште розмір запасу в налаштуваннях каси.",
    ),
    operator(
        "SHIFT_OPEN_MISSING_CASHIER",
        "Зміну не відкрито: запит не називає касира, а основного касира в каси немає. Додайте касира касі.",
    ),
    operator(
        "SHIFT_CLOSE_BY_OTHER_CASHIER",
        "Зміну не закрито: закрити її може касир, який її відкрив, або старший касир.",
    ),
    operator(
        "REQUEST_REFUSED_CASHIER_NOT_REGISTERED",
        "Запит відхилено: касира, якого назвала касова програма, немає на цій касі. Додайте касира \
         або виправте його в програмі.",
    ),
    operator(
        "REQUEST_REFUSED_CASHIER_KEY_UNAVAILABLE",
        "Запит відхилено: ключ касира не завантажено. Перевірте файл, пароль і строк дії ключа.",
    ),
    operator(
        "REQUEST_REFUSED_CASHIER_KEY_CHANGING",
        "Зміну не відкрито: шлюз саме переходить на новий ключ касира. Повторіть за кілька секунд.",
    ),
    operator(
        "SIGNER_CASHIER_MISMATCH",
        "Документ не видано: у зміні підписує лише касир, що її відкрив. Працюйте під цим касиром \
         або закрийте зміну і відкрийте нову.",
    ),
    operator(
        "INLINE_CASHIER_SHIFT_OPEN_ELSEWHERE",
        "Зміну не відкрито: у цього касира вже відкрита зміна на іншій касі. Закрийте ту зміну або \
         відкрийте цю іншим касиром.",
    ),
    operator(
        "SHIFT_OPEN_REFUSED_KEY_EXPIRING",
        "Зміну не відкрито: ключ касира скоро закінчується. Отримайте новий ключ і додайте його \
         касиру.",
    ),
    operator(
        "OFFLINE_BEGIN_REFUSED_OPENER_KEY_UNAVAILABLE",
        "Офлайн-сесію не відкрито: ключ касира, що відкрив зміну, не завантажено. Перевірте файл, \
         пароль і строк дії ключа.",
    ),
    operator(
        "SHIFT_RELEASE_REFUSED_NOT_SENIOR",
        "Зупинену зміну не закрито: Z-звіт для неї має видати старший касир.",
    ),
    operator(
        "SHIFT_RELEASE_REFUSED_AT_Z",
        "Зупинену зміну не закрито Z-звітом: не виконано одну з умов. Подивіться «Обслуговування» \
         каси.",
    ),
    operator(
        "INLINE_Z_NO_OPEN_SHIFT",
        "Z-звіт відхилено: на касі немає відкритої зміни. Нічого робити не треба.",
    ),
    operator(
        "STAGE_ACQUIRE_BLOCKED_REFUSED",
        "Запит відхилено: касу заблоковано. Причина й дії — в «Обслуговуванні» каси.",
    ),
    operator(
        "STAGE_ACQUIRE_STOP_MODE_REFUSED",
        "Запит відхилено: касу зупинено. Причина й дії — в «Обслуговуванні» каси.",
    ),
    operator(
        "SHIFT_OPEN_PENDING_DRAIN_OP_REFUSED",
        "Операцію відхилено: зміну відкрито офлайн, а її документи ще не передано податковій. \
         Повторіть, коли передача завершиться.",
    ),
    operator(
        "POST_LOCAL_CLOSE_SALE_REFUSED",
        "Операцію відхилено: зміну вже закрито офлайн. Після передачі документів податковій \
         відкрийте нову зміну.",
    ),
    operator(
        "OFFLINE_SHIFT_CLOSE_REFUSED",
        "Закриття зміни відхилено: в офлайні для цієї зміни воно неможливе. Повторіть, коли каса \
         повернеться онлайн.",
    ),
    operator(
        "OFFLINE_Z_REPORT_BACKLOG_DRAIN_PENDING_REFUSED",
        "Z-звіт відхилено: офлайн-документи зміни ще не передано податковій. Повторіть, коли \
         передача завершиться.",
    ),
    operator(
        "SHIFT_CLOSING_IN_FLIGHT_OP_REFUSED",
        "Операцію відхилено: попередня зміна ще закривається — її документи передаються \
         податковій. Повторіть, коли передача завершиться.",
    ),
    operator(
        "OFFLINE_LIFECYCLE_CODE_POOL_EMPTY_REFUSED",
        "Документ не видано офлайн: офлайн-коди закінчилися. Коли з'явиться зв'язок, запитайте \
         нові коди.",
    ),
    operator(
        "INV21_CASH_INSUFFICIENT_IN_LEASE",
        "Документ не видано: у касі недостатньо готівки для видачі. Внесіть готівку службовим \
         внесенням.",
    ),
    operator(
        "EXCISE_STAMP_RESALE_OBSERVED",
        "Чек видано, але в ньому акцизна марка, яку вже продано раніше. Перевірте пляшку і чек, \
         названий у журналі каси.",
    ),
    operator(
        "ADMIN_TIP_BLOCK_KEPT",
        "Блокування каси залишено: останній документ у податковій не збігається з останнім у \
         шлюзі. Подивіться «Обслуговування» каси.",
    ),
    operator(
        "TIP_GUARD_BLOCK_KEPT_AT_BOOT",
        "Під час запуску блокування каси залишено: останній документ у податковій не збігається з \
         останнім у шлюзі. Подивіться «Обслуговування» каси.",
    ),
    operator(
        "TIP_GUARD_STALE_LEDGER",
        "Касу заблоковано: останній документ у податковій не збігається з останнім у шлюзі. \
         Найчастіше базу відновлено зі старої копії або з касою працювала інша програма: див. \
         «Обслуговування» каси. Якщо не було ні того, ні іншого, це може бути вада шлюзу — \
         повідомте розробника.",
    ),
    operator(
        "ACCEPTED_RULING_NOT_CONFIRMED",
        "Рішення «прийнято» не записано: податкова не підтверджує номер документа. Перевірте \
         документ в Електронному кабінеті.",
    ),
    operator(
        "NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT",
        "Рішення «не прийнято» не записано: податкова має цей документ. Подивіться \
         «Обслуговування» каси.",
    ),
    operator(
        "NOT_ACCEPTED_RULING_UNPROVEN",
        "Рішення «не прийнято» записано, хоча відповідь податкової його не доводить. Перевірте \
         документ в Електронному кабінеті.",
    ),
    operator(
        "OPERATOR_COMPLETION",
        "Записано рішення щодо утриманого документа. Нічого робити не треба.",
    ),
    operator(
        "RULED_OUT_Z_NUMBER_LEFT_AS_GAP",
        "Номер неприйнятого Z-звіту не повернуто: у нумерації Z-звітів буде пропуск. Нічого робити \
         не треба.",
    ),
    operator(
        "OPERATOR_DELIVERY_RETRY",
        "Документ передано ще раз за рішенням оператора. Результат — в «Обслуговуванні» каси.",
    ),
    operator(
        "DELIVERY_RETRY_REFUSED",
        "Документ ще раз не передано: зараз це неможливо. Причину названо у відповіді на цю дію та \
         в журналі каси.",
    ),
    operator(
        "DELIVERY_RESUME_REFUSED",
        "Передачу офлайн-документів не продовжено: не виконано одну з умов. Подивіться \
         «Обслуговування» каси.",
    ),
    operator(
        "OFFLINE_SESSION_ABORTED",
        "Офлайн-сесію скасовано. Якщо каса після цього не працює, подивіться «Обслуговування» \
         каси.",
    ),
    operator(
        "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION",
        "Старший касир закрив зупинену зміну, каса знову працює. Нічого робити не треба.",
    ),
    operator(
        "ADMIN_STOP_MODE_RESET",
        "Оператор зняв зупинку каси. Нічого робити не треба.",
    ),
    operator(
        "ADMIN_SEED_OFFLINE_CODES",
        "Оператор завантажив офлайн-коди вручну. Нічого робити не треба.",
    ),
    operator(
        "ADMIN_BACKUP_RESTORED",
        "Оператор відновив базу даних з копії. Документи, видані після цієї копії, у шлюзі \
         відсутні: перевірте «Обслуговування» каси.",
    ),
    operator(
        "SHIFT_FORCE_TO_ERROR",
        "Зміну примусово переведено в стан помилки. Подивіться «Обслуговування» каси.",
    ),
    operator(
        "SHIFT_FORCE_TO_MANUAL_RECONCILIATION",
        "Зміну примусово передано на ручний розбір. Подивіться «Обслуговування» каси.",
    ),
    // The automatic Z was refused: whose matter it is says the refusal.
    AuditKind {
        kind: "AUTO_Z_SHIFT_LIMIT_ESCALATED",
        rule: Rule::AsTheRefusal,
        says: "Автоматичний Z-звіт після 24 годин зміни не вдався (код відмови вказано). Перевірте \
               стан каси і, якщо зміна досі відкрита, закрийте її Z-звітом.",
    },
    AuditKind {
        kind: "AUTO_Z_SCHEDULED_ESCALATED",
        rule: Rule::AsTheRefusal,
        says: "Z-звіт за розкладом не вдався (код відмови вказано). Перевірте стан каси і, якщо \
               зміна досі відкрита, закрийте її Z-звітом.",
    },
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
    // A page-made listener's port is taken by another program, or clashes with the file; or a
    // listener of either kind could not be moved to the network's address, or speaks HTTPS and has
    // no certificate it could be spoken with.
    operator(
        crate::runtime::page_listeners::NOT_SERVING_EVENT,
        "Адреса каси для касової програми не працює (або не працює з інших комп'ютерів): порт \
         зайнято іншою програмою, його вже названо у файлі налаштувань або немає придатного \
         сертифіката HTTPS. Звільніть порт чи вкажіть інший; для сертифіката — prro admin tls show.",
    ),
    operator(
        crate::runtime::page_listeners::CERTIFICATE_EXPIRES_EVENT,
        "Строк дії сертифіката HTTPS адреси каси закінчується або вже минув: касові програми \
         перестануть йому довіряти. Зробіть новий (prro admin tls renew) або встановіть свій і \
         передайте його касовим програмам.",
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
    // The tax service refused the offline session's END (`-14`: the key is not registered, …): the
    // register stays `GOING_ONLINE` until the cause is removed.
    operator(
        "OFFLINE_SESSION_END_REFUSED",
        "Податкова відмовила завершити офлайн-сесію: каса не повернеться онлайн, доки причину не \
         усунуто. Перевірте ключ касира і натисніть «Передати ще раз» в «Обслуговуванні» каси.",
    ),
    operator(
        "OFFLINE_END_ATTEMPTS_EXHAUSTED",
        "Офлайн-сесію не вдалося завершити після кількох спроб, більше шлюз сам не пробує. Усуньте \
         причину і натисніть «Передати ще раз» в «Обслуговуванні» каси.",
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
    // ── the calling program ──────────────────────────────────────────────────────────────────
    kind(
        "IDEMPOTENCY_CONFLICT",
        Decision::KnownDifference,
        "Касова програма надіслала з тим самим ключем інший запит: його відхилено. Зверніться до \
         розробника касової програми.",
    ),
    // ── not a problem: it ended well, or another row carries the event ───────────────────────
    not_a_problem("UPDATE_SWAPPED"),
    not_a_problem("UPDATE_RESOLVED"),
    not_a_problem("REGISTER_ADOPTED_FROM_TAX_SERVICE"),
    not_a_problem("REGISTER_ADOPT_Z_COUNTER_RAISED"),
    not_a_problem("SEND_NEVER_LEFT_REISSUED"),
    not_a_problem("SENT_HELD_BY_NEWER_CHAIN_CHECK"),
    not_a_problem("KVT1_HELD_BY_NEWER_CHAIN_CHECK"),
    not_a_problem("HELD_AUTO_RESOLVED"),
    not_a_problem("DELIVERY_RETRY_ACCEPTED"),
    not_a_problem("DELIVERY_RESUMED_AFTER_STOP"),
    not_a_problem("ADMIN_TIP_BLOCK_LIFTED"),
    not_a_problem("TIP_GUARD_BLOCK_LIFTED_AT_BOOT"),
    not_a_problem("ADMIN_GO_ONLINE"),
    not_a_problem("ADMIN_GO_OFFLINE"),
    // Beside the row that names the refusal.
    not_a_problem("INLINE_REFUSED_DOC_ABORTED"),
    // The shift is back where it was before a document never issued; the refusal, or the abort, has
    // a row of its own.
    not_a_problem(crate::services::shift::transition::ABORTED_SHIFT_DOCUMENT_UNDONE_EVENT),
    // The second row of a lost or refused answer to a code request: the request's own row
    // (`OFFLINE_CODES_REQUEST_AMBIGUOUS` / `_REFUSED`) is written before every one of them.
    not_a_problem("AUTO_REPLENISH_AMBIGUOUS"),
    not_a_problem("AUTO_REPLENISH_REFUSED"),
    // ── ours, decided: a state the code should never meet ────────────────────────────────────
    kind(
        "SUPERVISOR_LOOP_DIED",
        Decision::Ours,
        "Фонова задача шлюзу аварійно завершилась — повідомте розробника.",
    ),
    ours("UPDATE_NOT_RETRIED"),
    ours("UPDATE_PREFLIGHT_FAILED"),
    ours("UPDATE_ROLLBACK_REFUSED"),
    ours("UPDATE_ROLLED_BACK"),
    ours("ADMIN_FN_DEFAULTS_BOOTSTRAP_FAILED"),
    ours("EXCISE_STAMP_LEDGER_FAILED"),
    ours("SHIFT_CONFIRM_EDGE_DRIFT"),
    ours("HELD_RESEND_BYTES_DIFFER"),
    ours("OFFLINE_ACK_UNSTAMPED_ABORTED"),
    ours("INLINE_CONFIRM_DRIFT"),
    ours("INLINE_ERROR_REQUEST_LEFT_OPEN"),
    ours("SHIFT_RELEASE_INTERNAL"),
    ours("INLINE_SIGNER_CHECK_ERROR"),
    ours("INLINE_BUILD_REJECT"),
    ours("INLINE_ACQUIRE_ERROR"),
    ours("INLINE_NOOP_UNEXPECTED"),
    ours("INLINE_DISPATCH_ERROR"),
    ours("INLINE_SEND_ERROR"),
    ours("INLINE_Z_NODE_READ_ERROR"),
    ours("INLINE_Z_QUIESCENCE_ERROR"),
    ours("INLINE_Z_AGGREGATE_ERROR"),
    ours("INLINE_Z_BUILD_REJECT"),
    ours("INGRESS_NEW_ROW_RELEASE_FAILED"),
    ours("INGRESS_NEW_ROW_RELEASE_UNEXPECTED"),
    ours("SEAM_OK_WITH_FAILURE_STATE"),
    ours("SEAM_REQUEST_ID_MISMATCH"),
    ours("BOOT_STUCK_NON_TERMINAL_DOC"),
    ours("SHIFT_BOOT_ORPHAN_ERROR"),
    ours("BOOT_ER_RETRY_CLASS_INDETERMINATE"),
    ours("BOOT_PREPARED_REPLAY_DRIFT"),
    ours("BOOT_ENCRYPTED_REROUTED"),
    ours("BOOT_KVT2_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL"),
    ours("BOOT_KVT2_CHAIN_SEED_MISMATCH_NO_SHIFT"),
    ours("BOOT_KVT2_DISPATCH_FAILED"),
    ours("BOOT_DISPATCH_ERROR"),
    ours("INBOX_REAPER_NO_DOC_TERMINALISED"),
    ours(tax_answer_rows::NEVER_OWED_DOCUMENT_EVENT),
    ours("CONVERGE_ER_HOLD_INDETERMINATE"),
    ours("CONVERGE_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL"),
    ours("CONVERGE_CHAIN_SEED_MISMATCH_NO_SHIFT"),
    ours("REGISTER_ADOPT_ABORTED"),
    ours("KVT2_CONFIRM_STRUCTURAL_DRIFT"),
    ours("AUTO_REPLENISH_FORK_SUSPECTED"),
    ours("RETURN_ONLINE_PROBE_LOOP_ERROR"),
    ours("OFFLINE_DRAIN_HALTED_NO_ESCALATABLE_SHIFT"),
    // Everything is delivered and the session cannot be closed over a shift closed offline earlier:
    // the register rests `GOING_ONLINE`, where it must never rest.
    ours("OFFLINE_DRAIN_FINALIZE_REFUSED"),
    ours("SHIFT_FORCE_SEAM_TX_ISOLATION_VIOLATION"),
    ours("SHIFT_SENIOR_CLOSE_TX_ISOLATION_VIOLATION"),
    ours("SHIFT_INVARIANT_VIOLATION"),
    ours("TERMINAL_DOCUMENT_FOR_REQUEST_ID"),
    ours("COMMAND_INBOX_MISMATCH"),
    ours("C_ACQUIRE_SNAPSHOT_RELOAD_FAILED"),
    // Nothing in production writes these eight today.
    ours("MAC_RECOVERY_RESIGNED"),
    ours("MAC_RECOVERY_OFFLINE_ORIGIN_REFUSED"),
    ours("MAC_RECOVERY_HASH_NOT_EXTRACTABLE"),
    ours("INBOX_REJECTED"),
    ours("INLINE_Z_SURFACE_NOT_READY"),
    ours("INLINE_ADVANCE_DRIFT"),
    ours("INLINE_ADVANCE_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL"),
    ours("INLINE_ADVANCE_CHAIN_SEED_MISMATCH_NO_SHIFT"),
    // ── undecided: several causes, one of them ours ──────────────────────────────────────────
    undecided("UPDATE_ABORTED"),
    undecided("UPDATE_REFUSED"),
    undecided("AUTO_REPLENISH_LOCAL_FAILURE"),
    undecided("BOOT_DISPATCH_DEFERRED"),
    undecided("WRITE_PATH_DISPATCH_REFUSED"),
    undecided("INLINE_DISPATCH_REFUSED"),
    undecided("BOOT_RESUME_SENDING_TO_ERROR_RETRYABLE"),
    undecided("BOOT_DOC_ABORTED"),
    undecided("BOOT_SENT_LAST_CHK_MISMATCH_RM"),
    // Written by older versions; today's probe writes the row above.
    undecided("SENT_NOT_FOUND_ESCALATED_MANUAL"),
    undecided("BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED"),
    undecided("BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED"),
    undecided("BOOT_ER_ESCALATED_TO_MANUAL"),
    undecided("BOOT_ER_BUDGET_EXHAUSTED"),
    undecided("OFFLINE_DRAIN_ER_ESCALATED_TO_MANUAL"),
    undecided("BOOT_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL"),
    undecided("BOOT_ORPHANED_PENDING_DRAIN_SHIFT_NO_SHIFT"),
    undecided("OFFLINE_DRAIN_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL"),
    undecided("OFFLINE_DRAIN_ORPHANED_PENDING_DRAIN_SHIFT_NO_SHIFT"),
    undecided("OPERATOR_COMPLETION_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL"),
    undecided("OPERATOR_COMPLETION_ORPHANED_PENDING_DRAIN_SHIFT_NO_SHIFT"),
    undecided("CONVERGE_SUPERSEDED_SHIFT_BOUND_ESCALATE_MANUAL"),
    undecided("CONVERGE_SUPERSEDED_SHIFT_BOUND_CAS"),
    undecided("CONVERGE_SUPERSEDED_SHIFT_NO_SHIFT"),
    undecided("OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL"),
    undecided("OFFLINE_DRAIN_DOC_FAILED"),
    undecided("OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED"),
    undecided("OFFLINE_LIFECYCLE_NO_ACTIVE_SESSION_REFUSED"),
    undecided("INLINE_OFFLINE_REFUSED"),
    undecided("OFFLINE_ACK_REFUSED"),
    // These two: written by older versions; today the shift is taken back with the abort.
    undecided("INLINE_OFFLINE_LIFECYCLE_ABORT_ESCALATE_MANUAL"),
    undecided("INLINE_OFFLINE_LIFECYCLE_ABORT_NO_SHIFT"),
    undecided("INLINE_Z_SHIFT_REJECT"),
    undecided("INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL"),
    undecided("INLINE_Z_SHIFT_REJECT_NO_SHIFT"),
    undecided("INLINE_SIGN_FAIL"),
    undecided("SIGN_DETERMINISTIC_DEFECT_ABORTED"),
    undecided("INLINE_RESOLVE_TERMINAL"),
    undecided("INBOX_REAPER_ACCEPTED_CONVERGED_DONE"),
    undecided("INBOX_REAPER_FAILED_DOC_TERMINALISED"),
    undecided("HOT_ADD_BOOT_WORK_FAILED"),
    undecided("GUARD_REJECTED"),
    undecided("PROFILE_BINDING_MISSING"),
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
    // The cashier or the key.
    ("CASHIER_NOT_REGISTERED", Decision::OperatorAction),
    ("CASHIER_KEY_UNAVAILABLE", Decision::OperatorAction),
    ("CASHIER_KEY_CHANGING", Decision::OperatorAction),
    ("OPERATOR_KEY_EXPIRING", Decision::OperatorAction),
    ("SHIFT_OPENER_KEY_UNAVAILABLE", Decision::OperatorAction),
    ("SIGNER_CASHIER_MISMATCH", Decision::OperatorAction),
    ("CASHIER_SHIFT_OPEN_ELSEWHERE", Decision::OperatorAction),
    ("SHIFT_OPEN_MISSING_CASHIER", Decision::OperatorAction),
    ("SHIFT_CLOSE_BY_OTHER_CASHIER", Decision::OperatorAction),
    // A person has to decide, or to release the shift.
    ("AWAITS_OPERATOR_RULING", Decision::OperatorAction),
    ("SHIFT_MANUAL_RECON", Decision::OperatorAction),
    (
        "SHIFT_RELEASE_NEEDS_SENIOR_CASHIER",
        Decision::OperatorAction,
    ),
    (
        "SHIFT_RELEASE_NOT_IN_MANUAL_RECONCILIATION",
        Decision::OperatorAction,
    ),
    ("SHIFT_RELEASE_NODE_MODE", Decision::OperatorAction),
    ("SHIFT_RELEASE_DELIVERY_PENDING", Decision::OperatorAction),
    (
        "SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED",
        Decision::OperatorAction,
    ),
    (
        "SHIFT_RELEASE_CLOSE_DOCUMENT_PRESENT",
        Decision::OperatorAction,
    ),
    (
        "SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT",
        Decision::OperatorAction,
    ),
    ("SHIFT_RELEASE_NO_RULING", Decision::OperatorAction),
    ("SHIFT_RELEASE_SEED_NOT_CHAIN_TIP", Decision::OperatorAction),
    ("SHIFT_RELEASE_TIP_DIVERGED", Decision::OperatorAction),
    ("SHIFT_RELEASE_NO_SUBMITTED_TIP", Decision::OperatorAction),
    (
        "SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE",
        Decision::OperatorAction,
    ),
    (
        "SHIFT_RELEASE_SESSION_UNDELIVERED",
        Decision::OperatorAction,
    ),
    (
        "SHIFT_RELEASE_DETACHED_SHIFT_PRESENT",
        Decision::OperatorAction,
    ),
    // The shift's state does not allow the operation yet.
    ("SHIFT_OPEN_PENDING_DRAIN", Decision::OperatorAction),
    ("SHIFT_CLOSING_IN_FLIGHT", Decision::OperatorAction),
    ("POST_LOCAL_CLOSE_SALE_REFUSED", Decision::OperatorAction),
    (
        "OFFLINE_SHIFT_CLOSE_NOT_SUPPORTED",
        Decision::OperatorAction,
    ),
    ("Z_REPORT_BACKLOG_DRAIN_PENDING", Decision::OperatorAction),
    // A legal limit; the offline codes; the cash.
    ("SHIFT_DURATION_LIMIT_EXCEEDED", Decision::OperatorAction),
    ("OFFLINE_SESSION_LIMIT_EXCEEDED", Decision::OperatorAction),
    ("OFFLINE_MONTH_LIMIT_EXCEEDED", Decision::OperatorAction),
    ("OFFLINE_CODE_RESERVE_HELD", Decision::OperatorAction),
    ("OFFLINE_CODES_TOO_FEW_FOR_SHIFT", Decision::OperatorAction),
    ("OFFLINE_CODES_TOO_FEW_TO_CLOSE", Decision::OperatorAction),
    ("OFFLINE_LIFECYCLE_POOL_EMPTY", Decision::OperatorAction),
    ("OFFLINE_CODE_POOL_EXHAUSTED", Decision::OperatorAction),
    ("CASH_INSUFFICIENT", Decision::OperatorAction),
    ("CASH_INSUFFICIENT_IN_LEASE", Decision::OperatorAction),
    ("CASH_CAP_EXCEEDED", Decision::OperatorAction),
    // "Try again later": no link, the delivery is going, a neighbour document is in work, the
    // register cannot sign.
    ("DPS_UNREACHABLE", Decision::Environment),
    ("NODE_GOING_ONLINE", Decision::Environment),
    ("WRITE_GATE_SIBLING_PENDING", Decision::Environment),
    (
        "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE",
        Decision::Environment,
    ),
    ("NODE_CRYPTO_DEGRADED", Decision::Environment),
    // The tax service has not said what became of a receipt.
    ("Z_QUIESCENCE_PENDING", Decision::TaxService),
    ("NODE_WAITS_TAX_SERVICE", Decision::TaxService),
    ("REGISTER_DEREGISTERED", Decision::TaxService),
    ("FISCAL_REJECTED", Decision::TaxService),
    // Who may call (`runtime::ingress::callers`): the program needs its key, or the page its
    // origin listed.
    ("CALLER_KEY_REQUIRED", Decision::OperatorAction),
    ("CALLER_KEY_INVALID", Decision::OperatorAction),
    ("ORIGIN_NOT_ALLOWED", Decision::OperatorAction),
    ("HOST_NOT_ALLOWED", Decision::OperatorAction),
    ("HTTPS_REQUIRED", Decision::OperatorAction),
    // The caller's link.
    ("REQUEST_BODY_TIMEOUT", Decision::Environment),
    // The calling program's request does not meet the contract.
    ("CONTENT_TYPE_NOT_ALLOWED", Decision::KnownDifference),
    ("ARTICLE_CODE_INVALID", Decision::KnownDifference),
    ("DOCUMENT_TEXT_INVALID", Decision::KnownDifference),
    ("IDEMPOTENCY_KEY_RESERVED", Decision::KnownDifference),
    ("INVALID_CASHIER_ID", Decision::KnownDifference),
    ("BAD_REQUEST_KEY", Decision::KnownDifference),
    ("EPZ_PAYMENT_ID_TOO_LOW", Decision::KnownDifference),
    ("EPZ_MALFORMED_CARD_LEG", Decision::KnownDifference),
    ("ZERO_PRICE_LINE", Decision::KnownDifference),
    ("ZERO_PAYMENT_AMOUNT", Decision::KnownDifference),
    ("UNDERPAYMENT_REFUSED", Decision::KnownDifference),
    ("CHANGE_EXCEEDS_CASH", Decision::KnownDifference),
    ("RETURN_PAYMENTS_MISMATCH", Decision::KnownDifference),
    ("DECLARED_TOTAL_MISMATCH", Decision::KnownDifference),
    ("CASH_ROUNDING_TOO_LARGE", Decision::KnownDifference),
    ("CASH_ROUNDING_WITHOUT_CASH", Decision::KnownDifference),
    (
        "CASH_ROUNDING_TOTAL_NOT_POSITIVE",
        Decision::KnownDifference,
    ),
    ("CASH_ROUNDING_NOT_TEN_KOPECKS", Decision::KnownDifference),
    ("CASH_ROUNDING_NOT_SUPPORTED", Decision::KnownDifference),
    ("RECEIPT_DISCOUNT_REFUSED", Decision::KnownDifference),
    ("RECEIPT_DISCOUNT_NOT_SUPPORTED", Decision::KnownDifference),
    ("INBOX_REJECTED", Decision::KnownDifference),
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
    // Ours: a surface that is not there, and the family of the internal errors.
    ("NOT_IMPLEMENTED", Decision::Ours),
    ("Z_SURFACE_NOT_READY", Decision::Ours),
    ("INBOX_LEDGER_DRIFT", Decision::Ours),
    ("LEDGER_CORRUPTION", Decision::Ours),
    ("LEDGER_READ_FAILED", Decision::Ours),
    ("PAYMENT_LOOKUP_FAILED", Decision::Ours),
    ("NOT_SIGNABLE", Decision::Ours),
    ("SHIFT_INVARIANT_VIOLATION", Decision::Ours),
    ("INVALID_PAYLOAD", Decision::Ours),
    ("SIGNER_ID_MISSING", Decision::Ours),
    ("SHIFT_MISSING_FOR_FISCAL_DOC", Decision::Ours),
    ("SHIFT_ID_MISMATCH", Decision::Ours),
    ("CROSS_FN_MISMATCH", Decision::Ours),
    ("SIGN_INTERNAL", Decision::Ours),
    ("SEND_INTERNAL", Decision::Ours),
    ("ACQUIRE_INTERNAL", Decision::Ours),
    ("DISPATCH_INTERNAL", Decision::Ours),
    ("Z_DISPATCH_INTERNAL", Decision::Ours),
    ("REPLAY_LEDGER_DRIFT", Decision::Ours),
    ("INBOX_TERMINALISE_FAILED", Decision::Ours),
    ("OFFLINE_NODE_ONLINE_RACE", Decision::Ours),
    ("OFFLINE_NO_ACTIVE_SESSION", Decision::Ours),
    ("OFFLINE_SHIFT_NOT_OPENED", Decision::Ours),
    ("OFFLINE_DOC_STATE_CONFLICT", Decision::Ours),
    ("OFFLINE_CROSS_FN_MISMATCH", Decision::Ours),
    ("OFFLINE_DOC_NOT_FOUND", Decision::Ours),
    ("OFFLINE_UNSTAMPED_BARE_MAC_ABORTED", Decision::Ours),
    ("MISSING_DRIVER_ID", Decision::Ours),
    ("MISSING_BUSINESS_TS", Decision::Ours),
    ("MISSING_TOTAL_FOR_SALE", Decision::Ours),
    ("UNSUPPORTED_OPERATION", Decision::Ours),
    ("Z_CLASS_REQUIRES_AGGREGATION", Decision::Ours),
    ("PAYLOAD_HASH_MISMATCH", Decision::Ours),
    ("INVALID_IDENTITY", Decision::Ours),
    ("INTERNAL_ERROR", Decision::Ours),
    ("INTERNAL", Decision::Ours),
    // Undecided: a setting, a key or ours.
    ("TAX_CONFIG_DRIFT", Decision::Undecided),
    ("SIGN_FAILED", Decision::Undecided),
    ("MISSING_PROFILE_BINDING", Decision::Undecided),
    ("OFFLINE_LIFECYCLE_NO_SESSION", Decision::Undecided),
    ("OFFLINE_SESSION_BEGIN_PENDING", Decision::Undecided),
    ("DOC_ABORTED", Decision::Undecided),
];
