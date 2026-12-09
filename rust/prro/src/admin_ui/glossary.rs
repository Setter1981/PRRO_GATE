//! Ukrainian words for what the gateway names in code: operating mode, shift state,
//! attention flags, audit event types, severities, document types.
//!
//! Every function returns `None` for a name it does not know; the page then shows the raw
//! name (escaped) — only audit event types are expected to hit that path.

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
        _ => return None,
    })
}

/// `node_state.shift_state` (wire string of `ShiftState`).
pub fn shift_state(state: &str) -> Option<(&'static str, Tone)> {
    Some(match state {
        "CREATED" => ("зміна закрита", Tone::Neutral),
        "OPENING" => ("зміна відкривається", Tone::Info),
        "OPENED_LOCAL_PENDING_DRAIN" => {
            ("зміна відкрита офлайн (чекає передачі в ДПС)", Tone::Info)
        }
        "OPENED" => ("зміна відкрита", Tone::Ok),
        "CLOSING_LOCAL_PENDING_DRAIN" => (
            "зміна закривається (чекає передачі офлайн-чеків)",
            Tone::Info,
        ),
        "CLOSING" => ("зміна закривається", Tone::Info),
        "CLOSED" => ("зміна закрита", Tone::Neutral),
        "REQUIRES_MANUAL_RECONCILIATION" => ("зміна потребує ручного розбору", Tone::Bad),
        "ERROR" => ("помилка зміни", Tone::Bad),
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
        "NODE_BLOCKED" => "Каса заблокована: продаж неможливий.",
        "NODE_CRYPTO_DEGRADED" => "Не вдається підписувати документи — перевірте ключ касира.",
        "SHIFT_REQUIRES_MANUAL_RECONCILIATION" => {
            "Зміна потребує ручного розбору: ДПС не прийняла частину офлайн-документів."
        }
        "SHIFT_ERROR" => "Зміна в стані помилки — потрібне втручання.",
        "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION" => {
            "Є документи, які чекають на рішення людини (див. «Чеки, які ДПС не прийняв»)."
        }
        "NO_SIGNING_KEY" => "Ключ касира не завантажено — каса не може підписувати документи.",
        "KEY_EXPIRING" => "Ключ касира скоро закінчується — замовте новий.",
        "NO_OFFLINE_CODES" => "Закінчилися офлайн-коди: без зв'язку з ДПС каса не зможе працювати.",
        "OFFLINE_MONTH_LIMIT_REACHED" => "Вичерпано місячний ліміт роботи офлайн (168 год).",
        "AUTO_REPLENISH_STOPPED" => {
            "Автоматичний запит офлайн-кодів зупинено: остання спроба не отримала відповіді."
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
        "SELL" => "чек продажу",
        "RETURN" => "чек повернення",
        "SHIFT_OPEN" => "відкриття зміни",
        "SHIFT_CLOSE" => "закриття зміни",
        "Z_REPORT" => "Z-звіт",
        "X_REPORT" => "X-звіт",
        "SERVICE_IN" => "службове внесення",
        "SERVICE_OUT" => "службова видача",
        "CASH_WITHDRAWAL" => "видача готівки",
        "CASH_ADVANCE_EPZ" => "видача готівки за карткою",
        "OFFLINE_SESSION_BEGIN" => "початок офлайн-сесії",
        "OFFLINE_SESSION_END" => "кінець офлайн-сесії",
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
        "OFFLINE_DRAIN_KVT2_ADVANCED" => "ДПС підтвердила офлайн-документ",
        "SIGN_DETERMINISTIC_DEFECT_ABORTED" => "документ не підписано через помилку в даних",
        "SIGNER_CASHIER_MISMATCH" => "документ від іншого касира, ніж відкрив зміну",
        "WRITE_PATH_DISPATCH_REFUSED" => "запит відхилено",
        "SENT_NOT_FOUND_ESCALATED_MANUAL" => "ДПС не знайшла надісланий документ — потрібна людина",
        "MAC_RECOVERY_RESIGNED" => "документ перепідписано після відновлення ланцюжка",
        // Shift.
        "SHIFT_CLOSED_BY_SENIOR_CASHIER" => "зміну закрив старший касир",
        "SHIFT_FORCE_TO_MANUAL_RECONCILIATION" => "зміну передано на ручний розбір",
        "SHIFT_FORCE_TO_ERROR" => "зміну переведено в стан помилки",
        "SHIFT_OPEN_REFUSED_KEY_EXPIRING" => "зміну не відкрито: ключ касира закінчується",
        "SHIFT_DURATION_LIMIT_EXCEEDED" => "зміна триває понад 24 години",
        "AUTO_Z_QUIESCENCE_PENDING" => "автоматичний Z-звіт чекає завершення документів",
        // Node / offline.
        "NODE_GOING_ONLINE" => "каса повертається онлайн",
        "NODE_STOP_MODE" => "касу зупинено (стоп)",
        "NODE_BLOCKED" => "касу заблоковано",
        "NODE_CRYPTO_DEGRADED" => "проблема з ключем підпису",
        "ADMIN_GO_OFFLINE" => "оператор перевів касу в офлайн",
        "ADMIN_GO_ONLINE" => "оператор повернув касу онлайн",
        "ADMIN_SEED_OFFLINE_CODES" => "оператор завантажив офлайн-коди",
        "OFFLINE_SESSION_OPENED" => "почалася робота офлайн",
        "OFFLINE_SESSION_DRAIN_STARTED" => "почалася передача офлайн-документів",
        "OFFLINE_SESSION_CLOSED" => "робота офлайн завершена",
        "OFFLINE_SESSION_ABORTED" => "офлайн-сесію скасовано",
        "OFFLINE_SESSION_LIMIT_EXCEEDED" => "перевищено ліміт офлайн-сесії (36 год)",
        "OFFLINE_MONTH_LIMIT_EXCEEDED" => "перевищено місячний ліміт офлайну (168 год)",
        "RETURN_ONLINE_PROBE_ATTEMPT" => "перевірка зв'язку з ДПС",
        "RETURN_ONLINE_PROBE_SUCCESS" => "зв'язок з ДПС відновлено",
        "RETURN_ONLINE_PROBE_FAILED" => "зв'язку з ДПС немає",
        "TIP_GUARD_OK" => "ланцюжок документів звірено з ДПС",
        "TIP_GUARD_BLOCK_LIFTED_AT_BOOT" => "блокування знято після звірки з ДПС",
        "TIP_GUARD_BLOCK_KEPT_AT_BOOT" => "блокування залишено: ланцюжок не збігається з ДПС",
        // Operators / registry.
        "OPERATOR_KEY_LOAD_FAILED" => "не вдалося завантажити ключ касира",
        "OPERATOR_KEY_EXPIRING" => "ключ касира скоро закінчується",
        "REGISTRY_RELOADED" => "налаштування кас оновлено",
        "REGISTRY_REGISTER_BROUGHT_UP" => "касу підключено",
        "REQUEST_REFUSED_CASHIER_NOT_REGISTERED" => "запит відхилено: касира не зареєстровано",
        "REQUEST_REFUSED_CASHIER_KEY_UNAVAILABLE" => "запит відхилено: ключ касира недоступний",
        "SUPERVISOR_LOOP_DIED" => "збій фонового процесу шлюзу",
        _ => return None,
    })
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
            "NODE_BLOCKED",
            "NODE_CRYPTO_DEGRADED",
            "SHIFT_REQUIRES_MANUAL_RECONCILIATION",
            "SHIFT_ERROR",
            "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION",
            "NO_SIGNING_KEY",
            "KEY_EXPIRING",
            "NO_OFFLINE_CODES",
            "OFFLINE_MONTH_LIMIT_REACHED",
            "AUTO_REPLENISH_STOPPED",
        ] {
            assert!(attention(a).is_some(), "{a}");
        }
    }
}
