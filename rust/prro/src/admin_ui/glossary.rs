//! Ukrainian words for what the gateway names in code: operating mode, shift state,
//! attention flags, audit event types, severities, document types.
//!
//! Every function returns `None` for a name it does not know; the page then shows the raw
//! name (escaped) — only audit event types are expected to hit that path.

use crate::services::reconciliation::tax_answer::Reading;

/// Tone of a status word — colour is never the only signal, the word is always shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Info,
    Warn,
    Bad,
    Neutral,
}

impl Tone {
    pub fn class(self) -> &'static str {
        match self {
            Tone::Ok => "ok",
            Tone::Info => "info",
            Tone::Warn => "warn",
            Tone::Bad => "bad",
            Tone::Neutral => "neutral",
        }
    }
}

/// `node_state.mode` (wire string of `NodeMode`).
pub fn node_mode(mode: &str) -> Option<(&'static str, Tone)> {
    Some(match mode {
        "ONLINE" => ("онлайн", Tone::Ok),
        "GOING_OFFLINE" => ("переходить в офлайн", Tone::Info),
        "OFFLINE" => ("офлайн", Tone::Info),
        "GOING_ONLINE" => ("повертається онлайн", Tone::Info),
        "BLOCKED" => ("заблоковано", Tone::Bad),
        "STOP_MODE" => ("стоп — потрібна людина", Tone::Bad),
        "CRYPTO_DEGRADED" => ("проблема з ключем підпису", Tone::Bad),
        "DEREGISTERED" => ("знято з обліку в ДПС", Tone::Bad),
        _ => return None,
    })
}

/// A requisite of the header, by the name its field has on the pages.
pub fn header_field(field: crate::services::register_header::HeaderField) -> &'static str {
    use crate::services::register_header::HeaderField as F;
    match field {
        F::OrgName => "Назва підприємства",
        F::PointName => "Назва точки",
        F::Address => "Адреса",
        F::TaxNumber => "Податковий номер",
    }
}

/// `node_state.shift_state` (wire string of `ShiftState`) — shown after the label "Зміна".
pub fn shift_state(state: &str) -> Option<(&'static str, Tone)> {
    Some(match state {
        "CREATED" => ("закрита", Tone::Neutral),
        "OPENING" => ("відкривається", Tone::Info),
        "OPENED_LOCAL_PENDING_DRAIN" => ("відкрита офлайн (чекає передачі в ДПС)", Tone::Info),
        "OPENED" => ("відкрита", Tone::Ok),
        "CLOSING_LOCAL_PENDING_DRAIN" => ("закривається (чекає передачі офлайн-чеків)", Tone::Info),
        "CLOSING" => ("закривається", Tone::Info),
        "CLOSED" => ("закрита", Tone::Neutral),
        "REQUIRES_MANUAL_RECONCILIATION" => ("потребує ручного розбору", Tone::Bad),
        "ERROR" => ("помилка", Tone::Bad),
        _ => return None,
    })
}

/// Shift states in which a shift is open (or opening / closing) — opened-at and by whom
/// are worth showing.
pub fn shift_is_open(state: &str) -> bool {
    matches!(
        state,
        "OPENING"
            | "OPENED_LOCAL_PENDING_DRAIN"
            | "OPENED"
            | "CLOSING_LOCAL_PENDING_DRAIN"
            | "CLOSING"
            | "REQUIRES_MANUAL_RECONCILIATION"
    )
}

/// `services::register_health::attention` codes as sentences.
pub fn attention(code: &str) -> Option<&'static str> {
    Some(match code {
        "NODE_STOP_MODE" => {
            "Каса зупинена (стоп): продаж неможливий, доки людина не розбереться з причиною."
        }
        "WAITS_TAX_SERVICE" => {
            "ДПС ще не відповіла, чи прийняла останній документ каси: щойно відповість, каса \
             запрацює сама. Нічого робити не треба."
        }
        "NODE_BLOCKED" => "Каса заблокована: продаж неможливий.",
        "REGISTRATION_NOT_CONFIRMED" => {
            "ДПС відповіла, що касу не зареєстровано. Онлайн каса поки не видає чеків, але може \
             працювати офлайн. Служба перепитує ДПС сама; перевірте реєстрацію каси в \
             Електронному кабінеті."
        }
        "REGISTER_DEREGISTERED" => {
            "Касу знято з обліку в ДПС: жодного документа на ній більше не буде. Зареєструйте нову \
             касу й працюйте на її номері; непередані документи залишаються тут позначеними."
        }
        "NODE_CRYPTO_DEGRADED" => "Не вдається підписувати документи — перевірте ключ касира.",
        "DELIVERY_HELD_SELLING_OFFLINE" => {
            "Зв'язку з ДПС немає посеред передачі офлайн-документів: каса продає офлайн, а один \
             документ чекає, доки ДПС відповість. Щойно зв'язок повернеться, передача продовжиться \
             сама; якщо ні — зверніться до підтримки."
        }
        "SHIFT_REQUIRES_MANUAL_RECONCILIATION" => {
            "Зміна потребує ручного розбору: ДПС не прийняла частину офлайн-документів."
        }
        "SHIFT_ERROR" => "Зміна в стані помилки — потрібне втручання.",
        "SHIFT_DURATION_LIMIT_NEAR" => {
            "Зміна триває 23 години або довше: о 24 годині всі документи, крім Z-звіту, буде заборонено, а зміну закриє автоматичний Z-звіт — закрийте зміну."
        }
        "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION" => {
            "Є документи, які чекають на рішення людини (див. «Чеки, які ДПС не прийняв»)."
        }
        "NO_SIGNING_KEY" => "Ключ касира не завантажено — каса не може підписувати документи.",
        "KEY_EXPIRING" => "Ключ касира скоро закінчується — замовте новий.",
        "NO_OFFLINE_CODES" => "Закінчилися офлайн-коди: без зв'язку з ДПС каса не зможе працювати.",
        "OFFLINE_MONTH_LIMIT_REACHED" => "Вичерпано місячний ліміт роботи офлайн (168 год).",
        "AUTO_REPLENISH_STOPPED" => {
            "Автоматичний запит офлайн-кодів зупинено: остання спроба перервалася або ДПС \
             відповіла, що ланцюжок підписів розходиться. Запит відновиться сам, щойно ДПС \
             прийме наступний документ каси."
        }
        "CODES_REQUEST_PENDING_CHECK" => {
            "Відповідь ДПС на запит офлайн-кодів не надійшла — запит очікує перевірки: перед \
             наступним запитом кодів служба запитає в ДПС її останній чек."
        }
        "TAX_ANSWER_BEHIND" => "ДПС відповідає із запізненням: документ чекає підтвердження.",
        "DOCUMENT_NOT_CONFIRMED" => "ДПС не підтвердила документ: потрібна перевірка.",
        "OFFLINE_SESSION_END_REFUSED" => {
            "ДПС відмовила завершити офлайн-сесію: каса не повернеться онлайн, доки причину не \
             усунуто. Дія — «Передати ще раз» в обслуговуванні каси."
        }
        "OFFLINE_SESSION_END_NOT_SIGNED" => {
            "Ключ касира не підписав завершення офлайн-сесії: каса не повернеться онлайн, доки \
             ключ не запрацює. Перевірте ключ касира; дія — «Передати ще раз» в обслуговуванні \
             каси."
        }
        "OFFLINE_SESSION_FINALIZE_REFUSED" => {
            "Офлайн-документи передано, але офлайн-сесію не вдається закрити: каса не повернеться \
             онлайн і не продаватиме, доки не розібрано зміну, закриту офлайн. Зверніться до \
             підтримки."
        }
        "TLS_CERTIFICATE_EXPIRES" => {
            "Строк дії сертифіката HTTPS слухача каси закінчується або вже минув: касові програми \
             перестануть йому довіряти. Команда prro admin tls renew зробить новий; його передайте \
             касовим програмам."
        }
        "HEADER_INCOMPLETE" => {
            "У шапці чеків і звітів каси бракує обов'язкового реквізиту: назви підприємства, \
             назви точки, адреси або податкового номера. Каса працює, але документи друкуються \
             без нього — заповніть його в налаштуваннях каси, розділ «Шапка чека»."
        }
        _ => return None,
    })
}

/// `audit_log.severity`.
pub fn severity(s: &str) -> (&'static str, Tone) {
    match s {
        "INFO" => ("інформація", Tone::Neutral),
        "WARNING" => ("попередження", Tone::Warn),
        "ERROR" => ("помилка", Tone::Bad),
        _ => ("критично", Tone::Bad),
    }
}

/// `fiscal_documents.doc_type`.
pub fn doc_type(t: &str) -> Option<&'static str> {
    Some(match t {
        "SELL" => "продаж",
        "RETURN" => "повернення",
        "SHIFT_OPEN" => "відкриття зміни",
        "SHIFT_CLOSE" => "закриття зміни",
        "Z_REPORT" => "Z-звіт",
        "X_REPORT" => "X-звіт",
        "SERVICE_IN" => "службове внесення",
        "SERVICE_OUT" => "службове вилучення",
        "CASH_WITHDRAWAL" => "видача готівки",
        "CASH_ADVANCE_EPZ" => "видача готівки за карткою",
        "OFFLINE_SESSION_BEGIN" => "початок офлайн-сесії",
        "OFFLINE_SESSION_END" => "кінець офлайн-сесії",
        _ => return None,
    })
}

/// `fiscal_documents.state` in words. `offline_origin` — the document was issued offline
/// (then `SENDING`…`KVT2` mean it is being delivered, not that it was just issued). `ruled_out` —
/// a person ruled it "not accepted" (`fiscal_documents::is_ruled_out`): nobody is waited for.
pub fn doc_state(
    state: &str,
    offline_origin: bool,
    ruled_out: bool,
) -> Option<(&'static str, Tone)> {
    if ruled_out {
        return Some(("не прийнято — рішення ухвалено", Tone::Neutral));
    }
    Some(match (state, offline_origin) {
        ("ACK", _) => ("прийнято", Tone::Ok),
        ("SENT" | "KVT1" | "KVT2", false) => ("прийнято", Tone::Ok),
        ("SENT" | "KVT1" | "KVT2" | "SENDING", true) => ("досилається", Tone::Info),
        ("SENDING", false) => ("надсилається", Tone::Info),
        ("OFFLINE_LOCAL_ACK", _) => ("офлайн", Tone::Info),
        ("ERROR_RETRYABLE", _) => ("досилається", Tone::Warn),
        ("REJECTED", _) => ("не прийнято", Tone::Bad),
        ("REQUIRES_MANUAL_RECONCILIATION", _) => ("не прийнято — потрібна людина", Tone::Bad),
        ("CANCELLED", _) => ("скасовано", Tone::Neutral),
        ("ABORTED", _) => ("не видано", Tone::Neutral),
        ("PREPARED" | "SIGNED" | "ENCRYPTED", _) => ("готується", Tone::Info),
        _ => return None,
    })
}

/// A payment slip field (`pa`…`rrn` of a card payment) in words.
pub fn slip_field(key: &str) -> Option<&'static str> {
    Some(match key {
        "pa" => "еквайр",
        "pb" => "термінал",
        "pc" => "тип операції",
        "pd" => "картка",
        "pe" => "код авторизації",
        "psnm" => "платіжна система",
        "rrn" => "RRN",
        _ => return None,
    })
}

/// `audit_log.event_type`.
pub fn audit_event(event: &str) -> Option<&'static str> {
    Some(match event {
        // Admin page.
        "ADMIN_UI_LOGIN_OK" => "вхід в адмінку",
        "ADMIN_UI_LOGIN_FAILED" => "невдала спроба входу в адмінку",
        "ADMIN_UI_LOCKED" => "вхід в адмінку заблоковано на 5 хвилин",
        "ADMIN_UI_PIN_CHANGED" => "змінено PIN адмінки",
        "ADMIN_UI_CONSOLE_COMMAND" => "команда з каси-консолі",
        "ADMIN_FN_SCHEDULED_Z_SET" => "змінено Z-звіт за розкладом",
        "ADMIN_FN_CASH_CARRY_SET" => "змінено залишок готівки між змінами",
        "ADMIN_FN_CASH_ROUNDING_SET" => "змінено заокруглення готівки в касі-консолі",
        "ADMIN_FN_HEADER_SET" => "змінено шапку чеків і звітів каси",
        // «Доступ з мережі».
        "ADMIN_FN_NETWORK_SET" => "змінено, чи приймає каса запити з мережі",
        "ADMIN_FN_CALLER_KEY_REQUIRED_SET" => "змінено, чи потрібен ключ касової програми",
        "ADMIN_FN_CALLER_KEY_ADDED" => "створено ключ касової програми",
        "ADMIN_FN_CALLER_KEY_REVOKED" => "відкликано ключ касової програми",
        "ADMIN_FN_ORIGINS_SET" => "змінено перелік сторінок, яким дозволено звертатися до каси",
        "ADMIN_FN_TLS_SET" => "увімкнено або вимкнено HTTPS каси",
        "ADMIN_FN_TLS_CERT_MADE" => "створено сертифікат HTTPS каси",
        "ADMIN_FN_TLS_CERT_INSTALLED" => "встановлено власний сертифікат HTTPS каси",
        "ADMIN_FN_FIREWALL_RULE_SET" => "змінено правило брандмауера Windows для слухача каси",
        "FIREWALL_RULE_NOT_SET" => {
            "правило брандмауера Windows для слухача каси не змінено — команда для адміністратора \
             на сторінці «Налаштування», розділ «Доступ з мережі»"
        }
        // The register's permission to sell excisable goods (operator decision 2026-12-16; Law
        // № 3817-IX art. 34 — the licensees' register lists the registers' fiscal numbers,
        // art. 73 part 2 point 23 — the fine for a sale through a register not in it).
        "ADMIN_FN_EXCISE_SALE_SET" => "змінено налаштування продажу підакцизних товарів",
        "INGRESS_EXCISE_REFUSED" => {
            "документ не видано: продаж підакцизних товарів на касі не дозволено або немає коду \
             УКТ ЗЕД"
        }
        // Every register: a stamp is 4 Latin letters and 6 digits and given once per receipt. By
        // whole bottles only (a shop selling by the piece: the quantity is bottles), a whole
        // quantity and one stamp per bottle; a venue selling by volume (a restaurant: the
        // quantity is litres) leaves that setting off.
        "INGRESS_EXCISE_STAMP_REFUSED" => {
            "документ не видано: акцизна марка не з 4 латинських літер і 6 цифр, повторюється \
             або марок не стільки, скільки пляшок"
        }
        // The excise warnings (operator decision 2026-12-16): the receipt WAS issued; the problem
        // journal counts them per register and code heading.
        "INGRESS_EXCISE_WARNING_SPIRITS_NO_STAMP" => {
            "попередження, чек видано: спиртне без акцизної марки на касі, що продає лише цілими \
             пляшками"
        }
        "INGRESS_EXCISE_WARNING_ORDINARY_GROUP" => {
            "попередження, чек видано: товар, схожий на підакцизний, не в акцизній групі, а продаж \
             підакцизних товарів на касі не дозволено"
        }
        "INGRESS_EXCISE_WARNING_ORDINARY_CODE" => {
            "попередження, чек видано: акцизна група для товару, код якого не схожий на підакцизний"
        }
        // The ledger of excise stamps (operator decisions 2026-12-16, migration 055), step S1:
        // a resale is recorded, the receipt is issued; nothing is refused yet.
        "EXCISE_STAMP_RESALE_OBSERVED" => {
            "чек видано, але в ньому акцизна марка, вже продана раніше (поки лише записано)"
        }
        "EXCISE_STAMP_LEDGER_FAILED" => "акцизні марки чека не записано в облік марок (чек видано)",
        // Documents.
        "sign_inputs_pinned" => "дані документа зафіксовано",
        "doc_signed" => "документ підписано",
        "STAGE_SEND_INTENT_MARKED" => "документ відправляється в ДПС",
        "STAGE_SEND_RESULT" => "відповідь ДПС на документ",
        "STAGE_SEND_REJECTED" => "ДПС відхилила документ",
        "STAGE_SEND_TRANSIENT_RETRY" => "тимчасова помилка зв'язку, буде повтор",
        "STAGE_SEND_PROBE_REQUIRED" => "результат відправки невідомий — перевіряється",
        "STAGE_SEND_OPERATOR_ESCALATION" => "документ передано на рішення людини",
        "STAGE_SEND_WRAPPER_BUG" => "невідома відповідь ДПС — касу зупинено",
        "STAGE_SEND_FN_NOT_REGISTERED" => "ДПС не знає цю касу",
        "STAGE_FINALIZE_ACK" => "ДПС підтвердила документ",
        "OFFLINE_LOCAL_ACK_APPLIED" => "документ збережено офлайн",
        "OFFLINE_ACK_REFUSED" => "офлайн-документ відхилено",
        "OFFLINE_DRAIN_DOC_ADVANCED" => "офлайн-документ передано в ДПС",
        "OFFLINE_DRAIN_COMPLETED" => "усі офлайн-документи передано в ДПС",
        "OFFLINE_TAIL_RECHAINED" => {
            "не передані в ДПС офлайн-документи прив'язано до останнього запису ДПС і підписано знову"
        }
        "OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED" => {
            "офлайн-документи не передано: їх треба підписати знову, а це зараз неможливо"
        }
        "OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ" => {
            "офлайн-документи поки не передано: ДПС не відповіла, який документ у неї останній"
        }
        // Written by `kvt2_confirm` for online and offline documents alike: the journal says
        // which ([`document_event`]); without the document, the word true for both.
        "OFFLINE_DRAIN_KVT2_ADVANCED" => "ДПС підтвердила документ",
        "SIGN_DETERMINISTIC_DEFECT_ABORTED" => "документ не підписано через помилку в даних",
        "SIGNER_CASHIER_MISMATCH" => "документ від іншого касира, ніж відкрив зміну",
        "OFFLINE_BEGIN_REFUSED_OPENER_KEY_UNAVAILABLE" => {
            "офлайн-сесію не відкрито: ключ касира, що відкрив зміну, не завантажено"
        }
        "WRITE_PATH_DISPATCH_REFUSED" => "запит відхилено",
        "SENT_NOT_FOUND_ESCALATED_MANUAL" => "ДПС не знайшла надісланий документ — потрібна людина",
        "OPERATOR_DOCUMENT_RECHECK_REQUESTED" => {
            "документ перевіряється в ДПС ще раз (рішення оператора)"
        }
        "MAC_RECOVERY_RESIGNED" => "документ перепідписано після відновлення ланцюжка",
        // Shift.
        "SHIFT_CLOSED_BY_SENIOR_CASHIER" => "зміну закрив старший касир",
        "SHIFT_FORCE_TO_MANUAL_RECONCILIATION" => "зміну передано на ручний розбір",
        "SHIFT_FORCE_TO_ERROR" => "зміну переведено в стан помилки",
        "SHIFT_OPEN_REFUSED_KEY_EXPIRING" => "зміну не відкрито: ключ касира закінчується",
        "SHIFT_DURATION_LIMIT_EXCEEDED" => "зміна триває понад 24 години",
        "AUTO_Z_QUIESCENCE_PENDING" => "автоматичний Z-звіт чекає завершення документів",
        "Z_OVER_UNCONFIRMED_DOCUMENT" => {
            "Z-звіт видано, не чекаючи відповіді ДПС щодо чеків зміни; ці чеки враховано у звіті"
        }
        "AUTO_Z_SCHEDULED_DUE" => "настав час Z-звіту за розкладом",
        "AUTO_Z_SCHEDULED_CLOSED" => "зміну закрито Z-звітом за розкладом",
        "AUTO_Z_SCHEDULED_ESCALATED" => "Z-звіт за розкладом не пройшов",
        "AUTO_Z_ATTEMPTS_EXHAUSTED" => {
            "автоматичний Z-звіт не вдався після кількох спроб — закрийте зміну вручну"
        }
        "OFFLINE_BEGIN_ATTEMPTS_EXHAUSTED" => {
            "офлайн-сесію не вдалося почати після кількох спроб — офлайн-продажі неможливі"
        }
        "OFFLINE_SESSION_END_REFUSED" => "ДПС відмовила завершити офлайн-сесію",
        "OFFLINE_SESSION_END_NOT_SIGNED" => "ключ касира не підписав завершення офлайн-сесії",
        "OFFLINE_DRAIN_FINALIZE_REFUSED" => {
            "офлайн-сесію не вдалося закрити після передачі документів — потрібна людина"
        }
        "OFFLINE_END_ATTEMPTS_EXHAUSTED" => {
            "офлайн-сесію не вдалося завершити після кількох спроб — потрібна людина"
        }
        "INTERNAL_REQUEST_LEFT_OPEN_CLOSED" => {
            "закрито незавершений запит самого шлюзу (службу було перервано)"
        }
        // Node / offline.
        "NODE_GOING_ONLINE" => "каса повертається онлайн",
        "NODE_STOP_MODE" => "касу зупинено (стоп)",
        "NODE_WAITS_TAX_SERVICE" => "каса чекає відповіді ДПС про попередній документ",
        "NODE_BLOCKED" => "касу заблоковано",
        "REGISTRATION_NOT_CONFIRMED" => {
            "ДПС відповіла, що касу не зареєстровано: до підтвердження — лише офлайн"
        }
        "REGISTRATION_BLOCK_OF_OLDER_VERSION_LIFTED" => {
            "знято блокування через сумнів у реєстрації, яке поставила попередня версія"
        }
        "REGISTRATION_NOT_CONFIRMED_OVER_STOP" => {
            "ДПС відповіла, що касу не зареєстровано (каса вже була зупинена)"
        }
        "REGISTRATION_CONFIRMED_BLOCK_LIFTED" => "ДПС підтвердила реєстрацію каси: блокування знято",
        "REGISTRATION_CHECK_REGISTERED" => "перевірка реєстрації: касу зареєстровано",
        "REGISTRATION_CHECK_NOT_REGISTERED" => "перевірка реєстрації: ДПС каси не знає",
        "REGISTRATION_CHECK_SAYS_NOTHING" => "перевірка реєстрації: ДПС не відповіла",
        "BOOT_LEDGER_WITHOUT_NODE_STATE_DEREGISTERED" => {
            "запис стану каси втрачено; за журналом її знято з обліку в ДПС"
        }
        "REGISTER_DEREGISTERED" => "касу знято з обліку в ДПС",
        "REGISTER_DEREGISTERED_REFUSED" => "відхилено запит: касу знято з обліку в ДПС",
        "NODE_CRYPTO_DEGRADED" => "проблема з ключем підпису",
        "ADMIN_GO_OFFLINE" => "оператор перевів касу в офлайн",
        "OFFLINE_HOLD_REPLACED" => "змінено термін офлайну за командою",
        "OFFLINE_HOLD_REMOVED" => "офлайн за командою закінчився",
        "COLLECTOR_OFFLINE_WISH_REFUSED" => "відхилено команду збирача про офлайн",
        "ADMIN_GO_ONLINE" => "оператор повернув касу онлайн",
        "ADMIN_SEED_OFFLINE_CODES" => "оператор завантажив офлайн-коди",
        "OPERATOR_ACTION" => "дія оператора (адмінка або команда prro admin)",
        "DPS_LIVE_CHECK" => "перевірка зв'язку з ДПС (лише читання)",
        "CONTROL_CHANNEL_REFUSED" => "відхилено запит до службового каналу керування",
        "ADMIN_STOP_MODE_RESET" => "оператор зняв стоп",
        "OPERATOR_COMPLETION" => "оператор ухвалив рішення щодо утриманого документа",
        "RULED_OUT_Z_NUMBER_LEFT_AS_GAP" => {
            "номер скасованого Z-звіту не повернуто: у нумерації Z-звітів буде пропуск"
        }
        // Resume delivery (bd PRRO_GATE-frt): after the Accepted ruling on the document the
        // offline drain stopped at, the shifts return to their states before the stop.
        "DELIVERY_RESUMED_AFTER_STOP" => {
            "передачу офлайн-документів продовжено: зміни повернуто до стану перед зупинкою (зміну, \
             відкриття якої скасовано рішенням, закрито)"
        }
        "DELIVERY_RESUME_REFUSED" => "передачу офлайн-документів не продовжено (відмова)",
        "ACCEPTED_RULING_NOT_CONFIRMED" => {
            "рішення «прийнято» не записано: податкова не підтверджує номер документа"
        }
        "NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT" => {
            "рішення «не прийнято» не записано: податкова має цей документ"
        }
        "NOT_ACCEPTED_RULING_UNPROVEN" => {
            "рішення «не прийнято» ухвалено, хоча відповідь податкової його не доводить"
        }
        "OPERATOR_DELIVERY_RETRY" => "документ передано ще раз (рішення оператора)",
        "DELIVERY_RETRY_ACCEPTED" => {
            "податкова прийняла документ, переданий ще раз (або вже мала його)"
        }
        "DELIVERY_RETRY_REFUSED" => "документ ще раз не передано (відмова)",
        "OFFLINE_SESSION_OPENED" => "почалася робота офлайн",
        "OFFLINE_SESSION_DRAIN_STARTED" => "почалася передача офлайн-документів",
        "OFFLINE_SESSION_CLOSED" => "робота офлайн завершена",
        "OFFLINE_SESSION_ABORTED" => "офлайн-сесію скасовано",
        "OFFLINE_SESSION_LIMIT_EXCEEDED" => "перевищено ліміт офлайн-сесії (36 год)",
        "OFFLINE_MONTH_LIMIT_EXCEEDED" => "перевищено місячний ліміт офлайну (168 год)",
        "OFFLINE_SESSION_36H_PASSED_LIMIT_LIFTED" => {
            "офлайн-сесія триває понад 36 год — дозволено: ліміт знято (воєнний / надзвичайний стан)"
        }
        "OFFLINE_MONTH_168H_PASSED_LIMIT_LIFTED" => {
            "офлайн за місяць понад 168 год — дозволено: ліміт знято (воєнний / надзвичайний стан)"
        }
        "RETURN_ONLINE_PROBE_ATTEMPT" => "перевірка зв'язку з ДПС",
        "RETURN_ONLINE_PROBE_SUCCESS" => "зв'язок з ДПС відновлено",
        "RETURN_ONLINE_PROBE_FAILED" => "зв'язку з ДПС немає",
        "TIP_GUARD_OK" => "ланцюжок документів звірено з ДПС",
        "TIP_GUARD_DEFERRED_OWN_REQUEST" => {
            "останній запис у ДПС — наш запит кодів: офлайн-документи буде прив'язано до нього під час передачі"
        }
        "TIP_GUARD_DEFERRED_ANSWER_BEHIND" => {
            "під час запуску ДПС назвала старіший документ цієї каси: її відповідь запізнюється, касу не заблоковано"
        }
        "TIP_GUARD_DEFERRED_EMPTY_ANSWER" => {
            "під час запуску ДПС не назвала жодного документа цієї каси, хоча раніше їх приймала: касу не заблоковано"
        }
        "TIP_GUARD_DEFERRED_UNDECIDED_DOCUMENT" => {
            "під час запуску ДПС назвала документ, що чекає рішення людини: касу не заблоковано"
        }
        "TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT" => {
            "ДПС має документ, щодо якого записано рішення «не прийнято»"
        }
        "TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT" => "ДПС має документ, що чекає рішення людини",
        "TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT" => {
            "ДПС має документ, який шлюз вважав не переданим"
        }
        "TAX_ANSWER_ID_CONTENT_DISAGREE" => {
            "відповідь ДПС суперечлива: номер одного документа, а вміст — іншого"
        }
        "TAX_SERVICE_REFUSED_QUESTION" => "ДПС відмовила у відповіді про останній документ каси",
        "SENT_DOCUMENT_WAITS_ANSWER_BEHIND" => {
            "ДПС відповідає із запізненням: документ уже 15 хвилин чекає підтвердження"
        }
        "TIP_GUARD_STALE_LEDGER" => {
            "касу заблоковано під час запуску: документи в ДПС не збігаються з документами шлюза"
        }
        "TIP_GUARD_BLOCK_LIFTED_AT_BOOT" => "блокування знято після звірки з ДПС",
        "TIP_GUARD_BLOCK_KEPT_AT_BOOT" => "блокування залишено: ланцюжок не збігається з ДПС",
        "REGISTER_ADOPTED_FROM_TAX_SERVICE" => {
            "касу прийнято з ДПС: ланцюжок продовжено від останнього документа в ДПС"
        }
        "REGISTER_ADOPT_REFUSED" => "касу не прийнято з ДПС",
        "REGISTER_ADOPT_Z_COUNTER_RAISED" => "звірка з ДПС: піднято номер наступного Z-звіту",
        "REGISTER_ADOPT_NOT_ASKED" => "касу не прийнято з ДПС: ДПС не відповіла",
        "REGISTER_ADOPT_ABORTED" => "прийняття каси з ДПС перервано — нічого не записано",
        "REGISTER_ADOPT_NOTHING_TO_DO" => "звірка з ДПС: ланцюжок уже продовжує останній документ",
        "REGISTER_CHAIN_START_CONFIRMED" => "ДПС підтвердила: документів цієї каси ще немає",
        "OFFLINE_CODES_AFTER_TAKEN_NOT_ASKED" => {
            "касу додано чи прийнято, але офлайн-коди для неї не запитано"
        }
        // Operators / registry.
        "OPERATOR_KEY_LOAD_FAILED" => "не вдалося завантажити ключ касира",
        "OPERATOR_KEY_EXPIRING" => "ключ касира скоро закінчується",
        "REGISTRY_RELOADED" => "налаштування кас оновлено",
        "REGISTRY_REGISTER_BROUGHT_UP" => "касу підключено",
        "REQUEST_REFUSED_CASHIER_NOT_REGISTERED" => "запит відхилено: касира не зареєстровано",
        "REQUEST_REFUSED_CASHIER_KEY_UNAVAILABLE" => "запит відхилено: ключ касира недоступний",
        "REQUEST_REFUSED_CASHIER_KEY_CHANGING" => {
            "відкриття зміни відхилено: шлюз саме переходить на новий ключ касира"
        }
        "ADMIN_OPERATOR_NEXT_KEY_STAGED" => "касиру додано наступний ключ",
        "CASHIER_KEY_SWITCHED" => "касир перейшов на новий ключ",
        "CASHIER_KEY_SWITCH_FAILED" => "не вдалося перейти на новий ключ касира — працює старий",
        "ADMIN_OPERATOR_REMOVED" => "касира вилучено з каси",
        "ADMIN_PRIMARY_OPERATOR_STAGED" => "основного касира буде змінено після закриття зміни",
        "PRIMARY_OPERATOR_CHANGED" => "змінено основного касира каси",
        "ADMIN_PRIMARY_OPERATOR_STAGE_CANCELLED" => "зміну основного касира скасовано",
        "SUPERVISOR_LOOP_DIED" => "збій фонового процесу шлюзу",
        _ => return None,
    })
}

/// [`audit_event`] of a row about a document whose origin is known: `offline` — the document
/// was issued offline. The confirmation `kvt2_confirm` writes (`OFFLINE_DRAIN_KVT2_ADVANCED`)
/// is the same event for an online and an offline document.
pub fn document_event(event: &str, offline: Option<bool>) -> Option<&'static str> {
    match (event, offline) {
        ("OFFLINE_DRAIN_KVT2_ADVANCED", Some(true)) => Some("ДПС підтвердила офлайн-документ"),
        _ => audit_event(event),
    }
}

/// The details of a journal row in words, for a row whose payload is written for the code, not
/// for a person (an English rationale); `None` — the payload is shown as it is.
pub fn event_details(event: &str, payload: Option<&str>) -> Option<String> {
    if event == "EXCISE_STAMP_RESALE_OBSERVED" {
        return resale_details(payload?);
    }
    if event != "TIP_GUARD_STALE_LEDGER" {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(payload?).ok()?;
    let id = |key: &str| v[key].as_str().unwrap_or("невідомо").to_string();
    Some(match v["divergence"].as_str()? {
        "MISMATCH" => format!(
            "у ДПС останній документ — {}, у шлюзі — {}",
            id("dps_last_chk_id"),
            id("expected_server_fiscal_no")
        ),
        "RULED_OUT_DOCUMENT_TAKEN" => format!(
            "у ДПС останній документ — {}: щодо нього записано рішення «не прийнято», а ДПС його має; у шлюзі останній — {}",
            id("dps_last_chk_id"),
            id("expected_server_fiscal_no")
        ),
        "NOT_FOUND" => format!(
            "у ДПС немає жодного документа каси, у шлюзі останній — {}",
            id("expected_server_fiscal_no")
        ),
        "MALFORMED_TAIL" => {
            "останній надісланий документ шлюза не має фіскального номера ДПС".to_string()
        }
        _ => return None,
    })
}

/// `EXCISE_STAMP_RESALE_OBSERVED` in words: for every stamp, the earlier receipt that holds it —
/// its register, local number, state and business time — so the operator needs no database.
fn resale_details(payload: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    let stamps = v["stamps"].as_array()?;
    if stamps.is_empty() {
        return None;
    }
    let text = |s: &serde_json::Value, key: &str| s[key].as_str().unwrap_or("невідомо").to_string();
    let lines: Vec<String> = stamps
        .iter()
        .map(|s| {
            let state = s["earlier_state"]
                .as_str()
                .map(|st| {
                    // A holder of a stamp is never ruled out (`fiscal_documents::holds`).
                    doc_state(st, s["earlier_offline"].as_bool().unwrap_or(false), false)
                        .map(|(w, _)| w.to_string())
                        .unwrap_or_else(|| st.to_string())
                })
                .unwrap_or_else(|| "без документа".to_string());
            let lnd = s["earlier_lnd"]
                .as_i64()
                .map(|n| n.to_string())
                .unwrap_or_else(|| "—".to_string());
            let others = match s["earlier_holders"].as_i64() {
                Some(n) if n > 1 => format!("; усього чеків з нею: {n}"),
                _ => String::new(),
            };
            format!(
                "марка {} уже в чеку № {} каси {} від {} ({}{})",
                text(s, "stamp"),
                lnd,
                text(s, "earlier_fiscal_number"),
                text(s, "earlier_business_ts"),
                state,
                others
            )
        })
        .collect();
    Some(lines.join("; "))
}

/// Why the undelivered offline documents could not be signed again, by the `code` of the
/// `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED` row, and what a person can do about it.
pub fn rechain_refusal(code: &str) -> String {
    match code {
        "SIGNER_UNAVAILABLE" => "ключ касира, який їх підписав, не завантажено. Завантажте ключ — \
                                 служба спробує ще раз сама."
            .to_string(),
        "INPUTS_DIFFER" => "дані каси змінено після того, як їх видано. Поверніть податковий \
                            номер, під яким каса їх видала, — служба спробує ще раз сама."
            .to_string(),
        "CONCURRENT_CHANGE" | "SIGNING_FAILED" => {
            "підписати не вдалося; служба спробує ще раз сама.".to_string()
        }
        other => format!("{other}. Зверніться до підтримки: документи збережено, їх не скасовано."),
    }
}

/// What the tax service's answer said about a document, one sentence for each kind — what the command
/// line says by `Reading::said`.
pub fn tax_answer_said(reading: Reading) -> String {
    match reading {
        Reading::NoAnswer => "ДПС не відповіла.".to_string(),
        Reading::SaysNothing(_) => {
            "ДПС відповіла, але з відповіді не видно, які документи каси вона має.".to_string()
        }
        Reading::Refused { code } => format!(
            "ДПС відмовила у відповіді про останній документ каси{}.",
            code.map(|c| format!(" (код {c})")).unwrap_or_default()
        ),
        Reading::Empty { .. } => "ДПС не назвала жодного документа цієї каси.".to_string(),
        Reading::This => "Останній документ каси в ДПС — саме цей.".to_string(),
        Reading::Predecessor => "Останній у ДПС — той, що стоїть перед цим документом.".to_string(),
        Reading::OwnBehind { lnd } => format!("Останній у ДПС — старіший документ каси, № {lnd}."),
        Reading::OwnLater { lnd, .. } => {
            format!("Останній у ДПС — пізніший документ каси, № {lnd}.")
        }
        Reading::OwnRequest { .. } => "Останній у ДПС — запит офлайн-кодів цієї каси.".to_string(),
        Reading::OwnRuledOut { lnd } => format!(
            "Останній у ДПС — документ каси № {lnd}, щодо якого ухвалено рішення «не прийнято»."
        ),
        Reading::OwnUndecided { lnd } => format!(
            "Останній у ДПС — документ каси № {lnd}, що чекає рішення людини: спершу вирішіть щодо \
             нього."
        ),
        Reading::OwnNeverOwed { lnd } => {
            format!("Останній у ДПС — документ каси № {lnd}, який, за даними шлюзу, не надсилався.")
        }
        Reading::Foreign => "Останній у ДПС — документ, якого шлюз не знає.".to_string(),
    }
}

/// The action that takes a register back after the tip guard's block (rehearsal 2, F7).
pub const READOPT_ACTION: &str = "Прийняти касу заново";

/// A register the start's tip guard blocked on a mismatch: what happened, with both ids
/// (`None` — not known).
pub fn tip_block_sentence(tax_service_last: Option<&str>, gateway_last: Option<&str>) -> String {
    format!(
        "Касою працювали поза шлюзом або базу відновлено з копії: у ДПС останній документ — {}, \
         у шлюзі — {}.",
        tax_service_last.unwrap_or("невідомо"),
        gateway_last.unwrap_or("немає")
    )
}

/// Why [`READOPT_ACTION`] is not possible yet: `why` — the refusal in words.
pub fn readopt_unmet(why: &str) -> String {
    format!("{READOPT_ACTION} поки не можна. {why}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every wire value of the status contract has a word (no raw enum name on a card).
    #[test]
    fn every_mode_and_shift_state_has_a_word() {
        for m in [
            "ONLINE",
            "GOING_OFFLINE",
            "OFFLINE",
            "GOING_ONLINE",
            "BLOCKED",
            "STOP_MODE",
            "CRYPTO_DEGRADED",
            "DEREGISTERED",
        ] {
            assert!(node_mode(m).is_some(), "{m}");
        }
        for s in [
            "CREATED",
            "OPENING",
            "OPENED_LOCAL_PENDING_DRAIN",
            "OPENED",
            "CLOSING_LOCAL_PENDING_DRAIN",
            "CLOSING",
            "CLOSED",
            "REQUIRES_MANUAL_RECONCILIATION",
            "ERROR",
        ] {
            assert!(shift_state(s).is_some(), "{s}");
        }
        for a in [
            "NODE_STOP_MODE",
            "WAITS_TAX_SERVICE",
            "NODE_BLOCKED",
            "NODE_CRYPTO_DEGRADED",
            "REGISTRATION_NOT_CONFIRMED",
            "REGISTER_DEREGISTERED",
            "SHIFT_REQUIRES_MANUAL_RECONCILIATION",
            "SHIFT_ERROR",
            "SHIFT_DURATION_LIMIT_NEAR",
            "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION",
            "NO_SIGNING_KEY",
            "KEY_EXPIRING",
            "NO_OFFLINE_CODES",
            "OFFLINE_MONTH_LIMIT_REACHED",
            "AUTO_REPLENISH_STOPPED",
            "CODES_REQUEST_PENDING_CHECK",
            "TAX_ANSWER_BEHIND",
            "DOCUMENT_NOT_CONFIRMED",
            "OFFLINE_SESSION_END_REFUSED",
            "OFFLINE_SESSION_END_NOT_SIGNED",
            "OFFLINE_SESSION_FINALIZE_REFUSED",
            "TLS_CERTIFICATE_EXPIRES",
            "HEADER_INCOMPLETE",
        ] {
            assert!(attention(a).is_some(), "{a}");
        }
    }

    /// Why the kept receipts wait: the reason a person can remove names what to do, one that passes
    /// by itself says so, any other carries its code and sends to support.
    #[test]
    fn a_refused_rechain_says_what_to_do() {
        assert!(rechain_refusal("SIGNER_UNAVAILABLE").contains("Завантажте ключ"));
        assert!(rechain_refusal("INPUTS_DIFFER").contains("податковий номер"));
        for retried in ["CONCURRENT_CHANGE", "SIGNING_FAILED"] {
            let said = rechain_refusal(retried);
            assert!(said.contains("спробує ще раз сама") && !said.contains("підтримки"));
        }
        let said = rechain_refusal("BYTES_HAVE_LEFT");
        assert!(said.starts_with("BYTES_HAVE_LEFT") && said.contains("підтримки"));
    }

    /// F7 — the confirmation `kvt2_confirm` writes reads «…офлайн-документ» only for a document
    /// issued offline; an online one, or one not found, reads «ДПС підтвердила документ».
    #[test]
    fn a_confirmation_says_offline_only_for_an_offline_document() {
        let event = "OFFLINE_DRAIN_KVT2_ADVANCED";
        assert_eq!(
            document_event(event, Some(true)),
            Some("ДПС підтвердила офлайн-документ")
        );
        assert_eq!(
            document_event(event, Some(false)),
            Some("ДПС підтвердила документ")
        );
        assert_eq!(
            document_event(event, None),
            Some("ДПС підтвердила документ")
        );
        assert_eq!(audit_event(event), Some("ДПС підтвердила документ"));
        // Any other event reads as the glossary says, whatever the origin.
        assert_eq!(
            document_event("STAGE_FINALIZE_ACK", Some(true)),
            audit_event("STAGE_FINALIZE_ACK")
        );
    }

    /// F7 — the tip guard's block reads in words, and its details name both ids instead of the
    /// English rationale; a payload without a known divergence is shown as it is.
    #[test]
    fn the_tip_guard_block_reads_in_words() {
        assert_eq!(
            audit_event("TIP_GUARD_STALE_LEDGER"),
            Some("касу заблоковано під час запуску: документи в ДПС не збігаються з документами шлюза")
        );
        let mismatch = r#"{"divergence":"MISMATCH","expected_server_fiscal_no":"OUR-7","dps_last_chk_id":"THEIRS-9","rationale":"boot tip-guard: …"}"#;
        assert_eq!(
            event_details("TIP_GUARD_STALE_LEDGER", Some(mismatch)).as_deref(),
            Some("у ДПС останній документ — THEIRS-9, у шлюзі — OUR-7")
        );
        let not_found = r#"{"divergence":"NOT_FOUND","expected_server_fiscal_no":"OUR-7","dps_last_chk_id":"NotFound"}"#;
        assert_eq!(
            event_details("TIP_GUARD_STALE_LEDGER", Some(not_found)).as_deref(),
            Some("у ДПС немає жодного документа каси, у шлюзі останній — OUR-7")
        );
        let ruled_out = r#"{"divergence":"RULED_OUT_DOCUMENT_TAKEN","expected_server_fiscal_no":"SFN-5","dps_last_chk_id":"SFN-4"}"#;
        assert_eq!(
            event_details("TIP_GUARD_STALE_LEDGER", Some(ruled_out)).as_deref(),
            Some("у ДПС останній документ — SFN-4: щодо нього записано рішення «не прийнято», а ДПС його має; у шлюзі останній — SFN-5")
        );
        let malformed = r#"{"divergence":"MALFORMED_TAIL"}"#;
        assert_eq!(
            event_details("TIP_GUARD_STALE_LEDGER", Some(malformed)).as_deref(),
            Some("останній надісланий документ шлюза не має фіскального номера ДПС")
        );
        assert_eq!(
            event_details("TIP_GUARD_STALE_LEDGER", Some(r#"{"divergence":"NEW"}"#)),
            None
        );
        assert_eq!(
            event_details("TIP_GUARD_STALE_LEDGER", Some("not json")),
            None
        );
        assert_eq!(event_details("TIP_GUARD_STALE_LEDGER", None), None);
        assert_eq!(event_details("TIP_GUARD_OK", Some(mismatch)), None);
    }

    /// S1 (operator decisions 2026-12-16) — a resale observation reads in words: for each stamp
    /// the earlier receipt's local number, register, business time and state; a payload without
    /// stamps is shown as it is.
    #[test]
    fn a_resale_observation_reads_in_words() {
        assert!(audit_event("EXCISE_STAMP_RESALE_OBSERVED").is_some());
        assert!(audit_event("EXCISE_STAMP_LEDGER_FAILED").is_some());
        let payload = r#"{"fn":"4000000002","lnd":9,"stamps":[
            {"stamp":"ABCD000001","earlier_fiscal_number":"4000000001","earlier_lnd":5,
             "earlier_state":"ACK","earlier_offline":false,"earlier_business_ts":"2026-12-16T10:00:00Z"},
            {"stamp":"ABCD000002","earlier_fiscal_number":"4000000001","earlier_lnd":6,"earlier_holders":2,
             "earlier_state":"SENDING","earlier_offline":true,"earlier_business_ts":"2026-12-16T11:00:00Z"}]}"#;
        assert_eq!(
            event_details("EXCISE_STAMP_RESALE_OBSERVED", Some(payload)).as_deref(),
            Some(
                "марка ABCD000001 уже в чеку № 5 каси 4000000001 від 2026-12-16T10:00:00Z \
                 (прийнято); марка ABCD000002 уже в чеку № 6 каси 4000000001 від \
                 2026-12-16T11:00:00Z (досилається; усього чеків з нею: 2)"
            )
        );
        assert_eq!(
            event_details("EXCISE_STAMP_RESALE_OBSERVED", Some(r#"{"stamps":[]}"#)),
            None
        );
        assert_eq!(
            event_details("EXCISE_STAMP_RESALE_OBSERVED", Some("not json")),
            None
        );
        assert_eq!(event_details("EXCISE_STAMP_RESALE_OBSERVED", None), None);
    }

    /// F7 — the blocked register's card: what happened with both ids (a missing one in words),
    /// and why re-adoption is not possible yet.
    #[test]
    fn the_blocked_register_reads_with_both_ids() {
        assert_eq!(
            tip_block_sentence(Some("THEIRS-9"), Some("OUR-7")),
            "Касою працювали поза шлюзом або базу відновлено з копії: у ДПС останній документ — \
             THEIRS-9, у шлюзі — OUR-7."
        );
        assert_eq!(
            tip_block_sentence(None, None),
            "Касою працювали поза шлюзом або базу відновлено з копії: у ДПС останній документ — \
             невідомо, у шлюзі — немає."
        );
        assert_eq!(READOPT_ACTION, "Прийняти касу заново");
        assert_eq!(
            readopt_unmet("Зміна в шлюзі не закрита — спершу закрийте її."),
            "Прийняти касу заново поки не можна. Зміна в шлюзі не закрита — спершу закрийте її."
        );
    }
}
