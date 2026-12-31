//! Налаштування каси (tax groups, payment forms, offline settings, flags) and "Нова каса".
//!
//! Every change goes through the library function the matching `prro admin` command calls
//! (`admin_w4_z0::*_by`), with its checks, refusals and audit row — the row's actor is
//! [`AUDIT_ACTOR`]. A change holds the settings lock ([`begin_change`]).

use std::collections::{HashMap, HashSet};

use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};

use super::forms;
use super::glossary::{self, Tone};
use super::html::{self, esc, RegisterTab, Section};
use super::pages::{badge, internal_error, session, signed_in_page, signed_in_page_in, to_login};
use super::security::Session;
use super::{AdminSettings, AdminUiState, AUDIT_ACTOR};
use crate::admin_w4_z0::{
    self as cfg, AddFnArgs, AddTaxGroupArgs, CfgAdminError, HeaderChange, HeaderChangeObstacle,
    OfflineSettings,
};
use crate::db::models::enums::{FiscalMode, Severity};
use crate::db::repositories::cash_carry_settings::{self, CashCarryMode};
use crate::db::repositories::cash_rounding_settings::{self, CashRoundingMode};
use crate::db::repositories::{
    audit_log, excise_sale_settings, fiscal_number_config, print_settings,
};
use crate::runtime::page_listeners::{self, Cause, Clash, Effective, NoPort};
use crate::runtime::singleton::{self, PidLock, SettingsRefused};
use crate::services::offline_sync::auto_replenish;
use crate::services::register_header::{HeaderRefusal, HeaderValues};
use crate::services::write_path::tax_summary::SnapshotBuildError;

type FormMap = Form<HashMap<String, String>>;

// ───────────────────────────── shared ─────────────────────────────

/// Held while one settings change is made: this page's gate and the settings lock.
pub(super) struct Changing<'a> {
    _gate: tokio::sync::MutexGuard<'a, ()>,
    _lock: PidLock,
}

/// Take what a settings change needs, or say (in Ukrainian) why not now.
pub(super) async fn begin_change<'a>(
    st: &'a AdminUiState,
    s: &AdminSettings,
) -> Result<Changing<'a>, String> {
    let gate = st.inner.settings_gate.lock().await;
    match singleton::acquire_settings_in_service(&s.config.database.db_path) {
        Ok(lock) => Ok(Changing {
            _gate: gate,
            _lock: lock,
        }),
        Err(SettingsRefused::OtherSettingsCommand(_)) => Err(
            "Зараз налаштування змінює інша команда (prro admin …). Повторіть за хвилину."
                .to_string(),
        ),
        Err(e) => {
            tracing::error!(target: "prro::admin_ui", error = %e, "settings lock");
            Err("Не вдалося взяти блокування налаштувань — подробиці в журналі служби.".to_string())
        }
    }
}

/// A refusal of the settings functions in plain Ukrainian. The function's own sentence is
/// what the command line prints; an infrastructure failure goes to the service log only.
pub(super) fn cfg_error_text(e: &CfgAdminError) -> String {
    use CfgAdminError as E;
    match e {
        E::EmptyArgument(what) => format!("Поле «{what}» не може бути порожнім."),
        E::FiscalNumberNotInConfig(f) => format!("Каси {f} у шлюзі немає."),
        E::DuplicateTaxGroup(_, tx) => format!("Податкова група № {tx} уже є."),
        E::DuplicateActiveLetter(_, l) => {
            format!("Літеру «{l}» уже має інша податкова група.")
        }
        E::TaxGroupNotFound(_, tx) => format!("Податкової групи № {tx} немає."),
        E::UnusableTaxGroup(SnapshotBuildError::NotComputable { .. }) => {
            "Алгоритм (TXAL) — 0, 1 або 2: за іншим податок у чеку не порахувати.".to_string()
        }
        E::UnusableTaxGroup(_) => {
            "Ставка — від нуля, не більше двох знаків після коми: іншу в чек не записати."
                .to_string()
        }
        E::TaxChangeWithShiftNotClosed(..) => "Поки зміну каси не закрито, ставки податкових \
             груп не змінюються і групи не видаляються. Спершу закрийте зміну Z-звітом."
            .to_string(),
        E::PaymentFormChangeWithShiftNotClosed(..) => "Поки зміну каси не закрито, наявні \
             форми оплати не змінюються і не видаляються (нову додати можна). Спершу закрийте \
             зміну Z-звітом."
            .to_string(),
        E::ChangeWithDocumentNotFinished(_, obstacle) => format!(
            "Ставки податкових груп та форми оплати зараз змінити не можна: {}. Дочекайтеся, поки \
             його буде передано в ДПС. Нічого не змінено.",
            obstacle_text(obstacle)
        ),
        E::DuplicatePaymentMethod(_, i) => format!("Форма оплати № {i} уже є."),
        E::DuplicatePaymentName(_, n) => format!("Форма оплати з назвою «{n}» уже є."),
        E::PaymentMethodNotFound(_, i) => format!("Форми оплати № {i} немає."),
        E::InvalidPayIndex(_) => "Номер форми оплати — від 1 до 99.".to_string(),
        E::ProtectedSlotImmutable(_, i) => format!(
            "Форму оплати № {i} видалити не можна: її використовує слухач REST цієї каси \
             (форми 1–4 закріплені)."
        ),
        E::ProtectedSlotKind(_, i, cash, _) => format!(
            "Форма оплати № {i} має бути {} — так її розуміє слухач REST цієї каси.",
            if *cash {
                "готівковою"
            } else {
                "безготівковою"
            }
        ),
        E::DuplicateFiscalNumber(f) => format!("Каса {f} уже є в шлюзі."),
        E::AddressOfOtherKind(f, why) => format!(
            "Касу {f} не додано: {}. Для адміністратора: адреса ДПС у prro.toml.",
            super::gateway::route_refusal(why)
        ),
        E::InvalidFiscalNumber(_) => "Фіскальний номер — рівно 10 цифр.".to_string(),
        E::InvalidTaxNumber(_) => "Податковий номер — від 8 до 12 цифр.".to_string(),
        E::InvalidVatPayerInn(_) => "ІПН платника ПДВ — рівно 12 цифр.".to_string(),
        E::Header(HeaderRefusal::Empty(field)) => format!(
            "Поле «{}» порожнє: цей реквізит обов'язковий на чеках і звітах.",
            glossary::header_field(*field)
        ),
        E::Header(HeaderRefusal::Character { field, character }) => format!(
            "У полі «{}» є символ «{character}» (U+{:04X}), якого немає в windows-1251. Замініть \
             його.",
            glossary::header_field(*field),
            u32::from(*character)
        ),
        E::Header(HeaderRefusal::Control { field, character }) => format!(
            "У полі «{}» є керівний символ U+{:04X}. Приберіть його.",
            glossary::header_field(*field),
            u32::from(*character)
        ),
        E::PaymentNameNotWritable(fault) => {
            format!("Назва форми оплати не може бути в чеку: {fault}.")
        }
        E::HeaderNothingToChange => "Немає чого змінювати в шапці.".to_string(),
        E::HeaderChangeNeedsClosedShift(_, obstacle) => format!(
            "Податковий номер та ІПН зараз змінити не можна: {}. {} Нічого не змінено.",
            obstacle_text(obstacle),
            match obstacle {
                HeaderChangeObstacle::Shift { .. } => "Спершу закрийте її Z-звітом.",
                HeaderChangeObstacle::Document { .. } =>
                    "Дочекайтеся, поки його буде передано в ДПС.",
            }
        ),
        E::InvalidOfflineCodeRange(min, max) => {
            format!("Офлайн-коди: потрібно 0 ≤ мінімум ≤ максимум (зараз {min} і {max}).")
        }
        E::OfflineBatchNotAboveMinimum { min, batch } => format!(
            "Офлайн-коди: кількість «скільки просити» ({batch}) має бути більшою за мінімум вільних \
             ({min}), інакше шлюз не проситиме коди сам. Нічого не збережено."
        ),
        E::InvalidFiscalMode(_) => "Оберіть режим каси: тестова або фіскальна.".to_string(),
        E::Listener(e) => no_port_text(e),
        E::ListenerSlots(e) => format!(
            "Слухач не обслуговуватиме касу, доки її форми оплати 1–4 не такі, як він очікує \
             (1 — готівка, 2–4 — безготівкові): {e}"
        ),
        E::Infrastructure(detail) => {
            tracing::error!(target: "prro::admin_ui", error = %detail, "settings change failed");
            "Не вдалося зберегти — подробиці в журналі служби.".to_string()
        }
        other => super::network::refusal_text(other).unwrap_or_else(|| other.to_string()),
    }
}

/// What still uses the settings a document is built from.
fn obstacle_text(obstacle: &HeaderChangeObstacle) -> String {
    match obstacle {
        HeaderChangeObstacle::Shift { state } => format!(
            "зміну каси не закрито (стан: {})",
            glossary::shift_state(state).map_or(state.as_str(), |(words, _)| words)
        ),
        HeaderChangeObstacle::Document {
            document_id,
            lnd,
            state,
        } => format!("документ № {lnd} (стан {state}, id {document_id}) ще не завершено"),
    }
}

/// Why a register's listener got no port, in plain Ukrainian; what the system said stays in its
/// own words.
fn no_port_text(e: &NoPort) -> String {
    match e {
        NoPort::OutOfRange(_) => PORT_OUT_OF_RANGE.to_string(),
        NoPort::Clash(Clash::ServedByConfigFile(f)) => format!(
            "Слухача каси {f} задано у файлі prro.toml ([[listeners]]) — він і діє; змінюють \
             його там."
        ),
        NoPort::Clash(Clash::PortOfRegister {
            port,
            fiscal_number,
        }) => format!("Порт {port} уже має слухач каси {fiscal_number}. Вкажіть інший."),
        NoPort::Clash(Clash::PortOfGateway(port)) => {
            format!("Порт {port} займає сам шлюз (адмінка або канал керування). Вкажіть інший.")
        }
        NoPort::Clash(other) => other.to_string(),
        NoPort::Busy { port, why } => {
            format!("Порт {port} зайнятий або недоступний: {why}. Вкажіть інший.")
        }
        NoPort::NoneFree { first, last, why } => {
            format!("Вільного порту не знайшлося (перевірено з {first} по {last}): {why}.")
        }
    }
}

/// The refusal of a listener's port outside the range it may have.
const PORT_OUT_OF_RANGE: &str = "Порт слухача — число від 1024 до 65535.";

/// The port of the register's listener a person typed; empty — none (the gateway takes a free
/// one).
pub(super) fn listener_port(form: &HashMap<String, String>) -> Result<Option<u16>, String> {
    forms::int(
        form.get("listener_port").map(String::as_str),
        "Порт слухача",
    )?
    .map(|port| u16::try_from(port).map_err(|_| PORT_OUT_OF_RANGE.to_string()))
    .transpose()
}

/// A message above a page's content.
pub(super) fn notice(message: &str, tone: Tone) -> String {
    format!(
        "<p class=\"banner {}\" role=\"alert\">{}</p>",
        tone.class(),
        esc(message)
    )
}

fn csrf_field(sess: &Session) -> String {
    format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\">",
        esc(&sess.csrf)
    )
}

/// The page that says changing settings is not available here.
async fn unavailable(st: &AdminUiState, sess: &Session) -> Response {
    let body = "<div class=\"card\"><h1>Налаштування недоступні</h1><p>Ця адмінка запущена \
                без доступу до налаштувань. Скористайтеся командами <span class=\"mono\">prro \
                admin …</span>.</p><p><a href=\"/\">До списку кас</a></p></div>";
    let mut resp = signed_in_page(st, sess, "Налаштування недоступні", false, body).await;
    *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    resp
}

/// The signed-in session, a valid CSRF token and the settings — or the response that
/// refuses the POST.
pub(super) async fn post_guard<'a>(
    st: &'a AdminUiState,
    headers: &HeaderMap,
    csrf: Option<&str>,
) -> Result<(Session, &'a AdminSettings), Response> {
    let Some(sess) = session(st, headers) else {
        return Err(to_login());
    };
    if !sess.csrf_ok(csrf) {
        return Err(super::forbidden(
            "Форма застаріла або підроблена. Оновіть сторінку.",
        ));
    }
    match st.inner.settings.as_ref() {
        Some(s) => Ok((sess, s)),
        None => Err(unavailable(st, &sess).await),
    }
}

fn not_found_page(sess: &Session, fiscal_number: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Html(html::page(
            "Касу не знайдено",
            Some(&sess.csrf),
            None,
            &format!(
                "<div class=\"card\"><h1>Касу не знайдено</h1><p>Каси {} у шлюзі немає.</p>\
                 <p><a href=\"/\">До списку кас</a></p></div>",
                esc(fiscal_number)
            ),
        )),
    )
        .into_response()
}

/// The list of a register's settings groups, each a link to its card on the page.
const SETTINGS_SECTIONS: &str = "<nav class=\"toc\" aria-label=\"Розділи налаштувань\">\
     <a href=\"#shapka\">Шапка чека</a>\
     <a href=\"#slukhach\">Слухач</a><a href=\"#dostup\">Доступ з мережі</a>\
     <a href=\"#oflain\">Офлайн</a><a href=\"#z-rozklad\">Z-звіт за розкладом</a>\
     <a href=\"#zalyshok\">Залишок готівки</a><a href=\"#zaokruhlennia\">Заокруглення готівки</a>\
     <a href=\"#druk\">Друк</a>\
     <a href=\"#podatky\">Податкові групи</a><a href=\"#oplaty\">Форми оплати</a>\
     <a href=\"#prapory\">Прапорці</a></nav>";

fn fmt_rate(v: f64) -> String {
    let s = format!("{v}");
    s.replace('.', ",")
}

// ───────────────────────────── register settings ─────────────────────────────

/// `GET /kasa/:fn/nalashtuvannia`.
pub(super) async fn page(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    render(&st, &sess, &fiscal_number, None).await
}

pub(super) async fn render(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
    outcome: Option<Result<String, String>>,
) -> Response {
    let Some(s) = st.inner.settings.as_ref() else {
        return unavailable(st, sess).await;
    };
    let register = match fiscal_number_config::get(&st.inner.main, fiscal_number).await {
        Ok(Some(r)) => r,
        Ok(None) => return not_found_page(sess, fiscal_number),
        Err(e) => return internal_error("fiscal_number_config", &e),
    };
    let secure = &st.inner.secure;
    let taxes = match cfg::list_tax_groups(secure, fiscal_number).await {
        Ok(t) => t,
        Err(e) => return internal_error("tax_groups", &e),
    };
    let pays = match cfg::list_payment_methods(secure, fiscal_number).await {
        Ok(p) => p,
        Err(e) => return internal_error("payment_methods", &e),
    };
    let flags = match cfg::list_flags(secure, fiscal_number).await {
        Ok(f) => f,
        Err(e) => return internal_error("fn_integration_flags", &e),
    };
    let listeners = match page_listeners::load(&s.config, &st.inner.main).await {
        Ok(set) => set,
        Err(e) => return internal_error("register_listeners", &e),
    };
    let listener = listeners.rest_for(fiscal_number);
    let rest_listener = listener.is_some();
    let f = esc(fiscal_number);
    let csrf = csrf_field(sess);
    let base = format!("/kasa/{f}/nalashtuvannia");

    let mut body = format!(
        "{}<h1>Налаштування каси</h1>",
        html::register_head(fiscal_number, RegisterTab::Settings)
    );
    let status = match &outcome {
        Some(Ok(m)) => {
            body.push_str(&notice(m, Tone::Ok));
            StatusCode::OK
        }
        Some(Err(m)) => {
            body.push_str(&notice(m, Tone::Bad));
            StatusCode::BAD_REQUEST
        }
        None => StatusCode::OK,
    };
    body.push_str(&listener_trouble(st, fiscal_number));
    body.push_str(SETTINGS_SECTIONS);
    body.push_str(&header_section(&base, &csrf, &register));
    body.push_str(&listener_section(&base, &csrf, listener));
    match super::network::section(st, s, fiscal_number, &base, &csrf).await {
        Ok(card) => body.push_str(&card),
        Err(e) => return internal_error("caller_access", &e),
    }
    // Offline.
    let codes = s.config.offline.auto_replenish();
    let shown = auto_replenish::codes_in_force(
        &codes,
        register.min_offline_codes,
        register.max_offline_codes,
    );
    body.push_str(&format!(
        "<section class=\"card\" id=\"oflain\"><details><summary><h2>Офлайн</h2></summary>\
         <form method=\"post\" action=\"{base}/oflain\" \
         class=\"row-form\">{csrf}\
         <div><label><input type=\"checkbox\" name=\"offline_enabled\" value=\"1\"{}> \
         Каса може працювати офлайн</label></div>\
         <div><label for=\"omin\">Мінімум вільних кодів</label>\
         <input id=\"omin\" name=\"min_offline_codes\" inputmode=\"numeric\" value=\"{min}\"></div>\
         <div><label for=\"omax\">Скільки кодів просити</label>\
         <input id=\"omax\" name=\"max_offline_codes\" inputmode=\"numeric\" value=\"{max}\"></div>\
         <div><button type=\"submit\">Зберегти</button></div></form>\
         <p class=\"small\">{hint} Діє одразу: \
         служба читає ці значення щоразу, коли вирішує, чи переходити в офлайн і чи просити \
         коди.</p></details></section>",
        if register.offline_enabled {
            " checked"
        } else {
            ""
        },
        min = shown.min,
        max = shown.batch,
        hint = codes_hint(&codes),
    ));

    // Scheduled Z.
    let schedule =
        match crate::db::repositories::scheduled_z::get(&st.inner.main, fiscal_number).await {
            Ok(s) => s,
            Err(e) => return internal_error("scheduled_z", &e),
        };
    let z_now = match &schedule {
        Some(s) if s.enabled => format!(
            "Зараз: щодня о {} — служба сама зробить Z-звіт, якщо зміна відкрита.",
            s.at_text()
        ),
        _ => "Зараз вимкнено.".to_string(),
    };
    body.push_str(&format!(
        "<section class=\"card\" id=\"z-rozklad\"><details><summary><h2>Z-звіт за розкладом</h2>\
         <span class=\"now\">{z_now}</span></summary><form method=\"post\" \
         action=\"{base}/z-za-rozkladom\" class=\"row-form\">{csrf}\
         <div><label><input type=\"checkbox\" name=\"enabled\" value=\"1\"{}> Закривати зміну \
         щодня о</label></div>\
         <div><label for=\"zat\">Час (Київ), ГГ:ХХ</label>\
         <input id=\"zat\" name=\"at\" value=\"{}\" placeholder=\"22:00\" size=\"6\"></div>\
         <div><button type=\"submit\">Зберегти</button></div></form>\
         <p class=\"small\">{z_now} Обов'язковий Z через 24 години від відкриття зміни діє завжди, \
         незалежно від розкладу. Те саме — команда <span class=\"mono\">prro admin \
         set-scheduled-z</span>.</p></details></section>",
        if schedule.as_ref().is_some_and(|s| s.enabled) {
            " checked"
        } else {
            ""
        },
        esc(&schedule.as_ref().map(|s| s.at_text()).unwrap_or_default()),
        z_now = esc(&z_now),
    ));

    // Cash in the drawer across shifts.
    let carry = match cash_carry_settings::get(&st.inner.main, fiscal_number).await {
        Ok(m) => m,
        Err(e) => return internal_error("cash_carry_settings", &e),
    };
    body.push_str(&cash_carry_section(&base, &csrf, carry));

    // How the cash console rounds a cash receipt.
    let rounding = match cash_rounding_settings::get(&st.inner.main, fiscal_number).await {
        Ok(m) => m,
        Err(e) => return internal_error("cash_rounding_settings", &e),
    };
    body.push_str(&cash_rounding_section(&base, &csrf, rounding));

    // The sale of excisable goods.
    let excise = match excise_sale_settings::get(&st.inner.main, fiscal_number).await {
        Ok(a) => a,
        Err(e) => return internal_error("excise_sale_settings", &e),
    };
    body.push_str(&excise_sale_section(&base, &csrf, excise));

    // Printing.
    let ps = match print_settings::get(&st.inner.main, fiscal_number).await {
        Ok(p) => p,
        Err(e) => return internal_error("print_settings", &e),
    };
    let mm = print_settings::paper_mm(ps.paper);
    let checked = |on: bool| if on { " checked" } else { "" };
    body.push_str(&format!(
        "<section class=\"card\" id=\"druk\"><details><summary><h2>Друк</h2>\
         <span class=\"now\">{mm} мм</span></summary><form method=\"post\" action=\"{base}/druk\" \
         class=\"row-form\">{csrf}\
         <fieldset><legend>Ширина паперу</legend>\
         <label><input type=\"radio\" name=\"paper\" value=\"57\"{p57}> 57 мм</label>\
         <label><input type=\"radio\" name=\"paper\" value=\"80\"{p80}> 80 мм</label></fieldset>\
         <div><label><input type=\"checkbox\" name=\"console_auto_print\" value=\"1\"{auto}> \
         Друкувати одразу після документа з каси-консолі</label></div>\
         <div><label><input type=\"checkbox\" name=\"show_slip\" value=\"1\"{slip}> \
         Друкувати дані картки й термінала на чеку</label></div>\
         <div class=\"wide\"><label for=\"pfooter\">Текст унизу чека продажу — до {lines} \
         рядків, до {chars} символів у рядку</label>\
         <textarea id=\"pfooter\" name=\"footer\" rows=\"{lines}\" cols=\"48\">{footer}</textarea></div>\
         <div><button type=\"submit\">Зберегти</button></div></form>\
         <p class=\"small\">Діє одразу: для сторінки «Друк» і для друкованої форми, яку \
         отримує касова програма.</p></details></section>",
        p57 = checked(mm == 57),
        p80 = checked(mm == 80),
        auto = checked(ps.console_auto_print),
        slip = checked(ps.show_slip),
        lines = print_settings::FOOTER_MAX_LINES,
        chars = print_settings::FOOTER_MAX_LINE_CHARS,
        footer = esc(&ps.footer_text),
    ));

    // Tax groups.
    body.push_str(&format!(
        "<section class=\"card\" id=\"podatky\"><details><summary><h2>Податкові групи</h2>\
         <span class=\"badge neutral\">{}</span></summary>\
         <p class=\"small\">Діє з наступного чека.</p>\
         <div class=\"table-wrap\"><table class=\"edit-rows\"><thead><tr><th class=\"num\">№</th>\
         <th>Літера</th><th>Ставки</th><th></th></tr></thead><tbody>",
        taxes.len()
    ));
    for t in &taxes {
        body.push_str(&format!(
            "<tr><td class=\"num\">{n}</td><td>{l}</td><td>\
             <form method=\"post\" action=\"{base}/podatky/{n}\" class=\"row-form\">{csrf}\
             <div><label>ПДВ, %</label><input name=\"txpr\" value=\"{tx}\"></div>\
             <div><label>Акциз / збір, %</label><input name=\"dtpr\" value=\"{dt}\"></div>\
             <div><label>Алгоритм (TXAL)</label><input name=\"txal\" inputmode=\"numeric\" value=\"{al}\"></div>\
             <div><button class=\"secondary\" type=\"submit\">Змінити</button></div></form></td><td>\
             <form method=\"post\" action=\"{base}/podatky/{n}/vydalyty\">{csrf}\
             <button class=\"danger\" type=\"submit\">Видалити</button></form></td></tr>",
            n = t.tx_num,
            l = esc(&t.letter),
            tx = esc(&fmt_rate(t.txpr)),
            dt = esc(&fmt_rate(t.dtpr)),
            al = t.txal,
        ));
    }
    body.push_str(&format!(
        "</tbody></table></div><h3>Додати податкову групу</h3>\
         <form method=\"post\" action=\"{base}/podatky\" class=\"row-form\">{csrf}\
         <div><label>№ групи</label><input name=\"tx_num\" inputmode=\"numeric\" required></div>\
         <div><label>Літера</label><input name=\"letter\" required></div>\
         <div><label>ПДВ, %</label><input name=\"txpr\" value=\"0\"></div>\
         <div><label>Акциз / збір, %</label><input name=\"dtpr\" value=\"0\"></div>\
         <div><label>Алгоритм (TXAL)</label><input name=\"txal\" inputmode=\"numeric\" value=\"0\"></div>\
         <div><button type=\"submit\">Додати</button></div></form></details></section>"
    ));

    // Payment forms.
    body.push_str(&format!(
        "<section class=\"card\" id=\"oplaty\"><details><summary><h2>Форми оплати</h2>\
         <span class=\"badge neutral\">{}</span></summary>\
         <p class=\"small\">Діє з наступного чека.",
        pays.len()
    ));
    if rest_listener {
        body.push_str(
            " Форми 1–4 закріплені за слухачем REST цієї каси: їх не можна видалити, \
             1 — завжди готівка, 2–4 — безготівкові.",
        );
    }
    body.push_str(
        "</p><div class=\"table-wrap\"><table class=\"edit-rows\"><thead><tr><th class=\"num\">№</th>\
         <th>Назва і вид</th><th></th></tr></thead><tbody>",
    );
    for p in &pays {
        body.push_str(&format!(
            "<tr><td class=\"num\">{n}</td><td>\
             <form method=\"post\" action=\"{base}/oplaty/{n}\" class=\"row-form\">{csrf}\
             <div><label>Назва</label><input name=\"name\" value=\"{name}\" required></div>\
             <div><label><input type=\"checkbox\" name=\"cash\" value=\"1\"{c}> готівка</label></div>\
             <div><button class=\"secondary\" type=\"submit\">Змінити</button></div></form></td><td>\
             <form method=\"post\" action=\"{base}/oplaty/{n}/vydalyty\">{csrf}\
             <button class=\"danger\" type=\"submit\">Видалити</button></form></td></tr>",
            n = p.pay_index,
            name = esc(&p.name),
            c = if p.iscash { " checked" } else { "" },
        ));
    }
    body.push_str(&format!(
        "</tbody></table></div><h3>Додати форму оплати</h3>\
         <form method=\"post\" action=\"{base}/oplaty\" class=\"row-form\">{csrf}\
         <div><label>№ (1–99)</label><input name=\"pay_index\" inputmode=\"numeric\" required></div>\
         <div><label>Назва</label><input name=\"name\" required></div>\
         <div><label><input type=\"checkbox\" name=\"cash\" value=\"1\"> готівка</label></div>\
         <div><button type=\"submit\">Додати</button></div></form></details></section>"
    ));

    // Flags.
    body.push_str(&format!(
        "<section class=\"card\" id=\"prapory\"><details><summary><h2>Прапорці</h2>\
         <span class=\"badge neutral\">{}</span></summary><p class=\"small\">Зберігаються \
         для інтеграцій (як команда <span class=\"mono\">prro admin set-flag</span>); служба \
         зараз їх не читає.</p>",
        flags.len()
    ));
    if !flags.is_empty() {
        body.push_str(
            "<div class=\"table-wrap\"><table class=\"edit-rows\"><thead><tr><th>Прапорець</th>\
             <th>Значення</th></tr></thead><tbody>",
        );
        for fl in &flags {
            body.push_str(&format!(
                "<tr><td class=\"mono\">{n}</td><td>\
                 <form method=\"post\" action=\"{base}/prapory\" class=\"row-form\">{csrf}\
                 <input type=\"hidden\" name=\"name\" value=\"{n}\">\
                 <div><input name=\"value\" value=\"{v}\"></div>\
                 <div><button class=\"secondary\" type=\"submit\">Змінити</button></div></form></td></tr>",
                n = esc(&fl.flag_name),
                v = esc(&fl.flag_value),
            ));
        }
        body.push_str("</tbody></table></div>");
    }
    body.push_str(&format!(
        "<h3>Встановити прапорець</h3>\
         <form method=\"post\" action=\"{base}/prapory\" class=\"row-form\">{csrf}\
         <div><label>Назва</label><input name=\"name\" required></div>\
         <div><label>Значення</label><input name=\"value\"></div>\
         <div><button type=\"submit\">Встановити</button></div></form></details></section>"
    ));

    let mut resp = signed_in_page(
        st,
        sess,
        &format!("Налаштування каси {fiscal_number}"),
        false,
        &body,
    )
    .await;
    if resp.status() == StatusCode::OK {
        *resp.status_mut() = status;
    }
    resp
}

/// Run one change of a register's settings and show the settings page with its outcome.
pub(super) async fn change<F, Fut>(
    st: AdminUiState,
    fiscal_number: String,
    headers: HeaderMap,
    form: HashMap<String, String>,
    run: F,
) -> Response
where
    F: FnOnce(AdminUiState, AdminSettings, String, HashMap<String, String>) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let s = s.clone();
    let outcome = {
        match begin_change(&st, &s).await {
            Err(m) => Err(m),
            Ok(_changing) => run(st.clone(), s, fiscal_number.clone(), form).await,
        }
    };
    render(&st, &sess, &fiscal_number, Some(outcome)).await
}

pub(super) fn actor() -> Option<&'static str> {
    Some(AUDIT_ACTOR)
}

/// The two offline-code numbers of a form — which shows the ones in force
/// ([`auto_replenish::codes_in_force`]) — as they are stored: one equal to the gateway's is `0`
/// (the register follows the gateway), any other is itself.
///
/// The table holds only `0 ≤ min ≤ max`, so beside a minimum of the register's own the second
/// number cannot be `0`: it is stored as the number itself.
pub(super) fn stored_codes(general: &auto_replenish::Settings, min: i64, max: i64) -> (i64, i64) {
    let own = |typed: i64, gateways: i64| if typed == gateways { 0 } else { typed };
    match (own(min, general.min_free), own(max, general.batch)) {
        (min, 0) if min > 0 => (min, general.batch),
        pair => pair,
    }
}

/// The gateway's two numbers, said under the fields.
pub(super) fn codes_hint(general: &auto_replenish::Settings) -> String {
    format!(
        "Типово — як у налаштуваннях шлюзу: {} і {}.",
        general.min_free, general.batch
    )
}

/// `POST /kasa/:fn/nalashtuvannia/oflain` — `prro admin set-offline`.
pub(super) async fn offline_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, s, f, form| async move {
            let min = forms::int(
                form.get("min_offline_codes").map(String::as_str),
                "Мінімум вільних кодів",
            )?;
            let max = forms::int(
                form.get("max_offline_codes").map(String::as_str),
                "Скільки кодів просити",
            )?;
            // An empty field keeps the register's number.
            let now = fiscal_number_config::get(&st.inner.main, &f)
                .await
                .map_err(|e| cfg_error_text(&CfgAdminError::Infrastructure(e.to_string())))?
                .ok_or_else(|| {
                    cfg_error_text(&CfgAdminError::FiscalNumberNotInConfig(f.clone()))
                })?;
            let general = s.config.offline.auto_replenish();
            let (min, max) = stored_codes(
                &general,
                min.unwrap_or(now.min_offline_codes),
                max.unwrap_or(now.max_offline_codes),
            );
            cfg::set_offline_settings_by(
                &st.inner.main,
                &f,
                OfflineSettings {
                    offline_enabled: Some(form.contains_key("offline_enabled")),
                    min_offline_codes: Some(min),
                    max_offline_codes: Some(max),
                },
                &general,
                actor(),
            )
            .await
            .map_err(|e| cfg_error_text(&e))?;
            Ok("Офлайн-налаштування збережено. Діють одразу.".to_string())
        },
    )
    .await
}

/// `POST /kasa/:fn/nalashtuvannia/z-za-rozkladom` — `prro admin set-scheduled-z`.
pub(super) async fn scheduled_z_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, _s, f, form| async move {
            let at = form
                .get("at")
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let on = form.contains_key("enabled");
            let change = if on {
                if at.is_empty() {
                    return Err("Вкажіть час Z-звіту, наприклад 22:00.".to_string());
                }
                cfg::ScheduledZChange::At(at.clone())
            } else {
                cfg::ScheduledZChange::Off
            };
            cfg::set_scheduled_z_by(&st.inner.main, &f, change, actor())
                .await
                .map_err(|e| match e {
                    CfgAdminError::InvalidScheduledZTime(_) => {
                        "Час — у вигляді ГГ:ХХ, від 00:00 до 23:59.".to_string()
                    }
                    other => cfg_error_text(&other),
                })?;
            Ok(if on {
                format!("Z-звіт за розкладом: щодня о {at}. Діє з наступної перевірки служби.")
            } else {
                "Z-звіт за розкладом вимкнено. Z через 24 години діє, як і раніше.".to_string()
            })
        },
    )
    .await
}

/// The banner of a register whose listener does not serve, or not where its settings say: why, in the
/// system's own words, and what to put right — the port, the certificate, or what the words say;
/// empty — there is nothing to say.
pub(super) fn listener_trouble(st: &AdminUiState, fiscal_number: &str) -> String {
    let service = st.inner.page_listeners.as_ref();
    let Some(trouble) = service.and_then(|p| p.trouble(fiscal_number)) else {
        return String::new();
    };
    let in_force = service.and_then(|p| p.in_force(fiscal_number));
    let state = if in_force.is_some() {
        "Слухач каси відповідає не так, як задано"
    } else {
        "Слухач каси не приймає запитів"
    };
    let page = format!("/kasa/{}/nalashtuvannia", esc(fiscal_number));
    let advice = match trouble.cause {
        Cause::Port => format!(
            "Звільніть порт — шлюз пробує його знову сам — або \
             <a href=\"{page}#slukhach\">оберіть інший порт</a>."
        ),
        Cause::Certificate => format!(
            "Причина — сертифікат HTTPS: <a href=\"{page}#dostup\">створіть новий, вкажіть свої \
             файли або вимкніть HTTPS</a>."
        ),
        Cause::Other => "Усуньте причину — шлюз перевіряє її знову сам.".to_string(),
    };
    format!(
        "<p class=\"banner warn\" role=\"alert\">{state}: {}. Сама каса працює. {advice}</p>",
        esc(&trouble.why),
    )
}

/// The section «Слухач» of the register's settings page: the address for the cash-register
/// program, where it comes from, and — unless it is the config file's — its port.
fn listener_section(base: &str, csrf: &str, listener: Option<&Effective>) -> String {
    let now = listener.map_or("немає".to_string(), Effective::address);
    let body = match listener {
        Some(l) if !l.page_made => format!(
            "<p>Адреса для касової програми: <span class=\"mono\">{}</span></p>\
             <p class=\"small\">Слухача задано у файлі prro.toml (розділ [[listeners]]): його \
             змінюють там, з перезапуском служби.</p>",
            esc(&l.url())
        ),
        _ => {
            let (about, port, button) = match listener {
                Some(l) => (
                    format!(
                        "<p>Адреса для касової програми: <span class=\"mono\">{}</span></p>",
                        esc(&l.url())
                    ),
                    l.cfg.port.to_string(),
                    "Змінити порт",
                ),
                None => (
                    "<p>У каси немає слухача: касова програма не має куди надсилати запити.</p>"
                        .to_string(),
                    String::new(),
                    "Створити слухача",
                ),
            };
            format!(
                "{about}<form method=\"post\" action=\"{base}/slukhach\" class=\"row-form\">{csrf}\
                 <div><label for=\"lport\">Порт (порожньо — шлюз візьме вільний)</label>\
                 <input id=\"lport\" name=\"listener_port\" inputmode=\"numeric\" value=\"{port}\" \
                 size=\"6\"></div><div><button type=\"submit\">{button}</button></div></form>\
                 <p class=\"small\">Діє одразу, без перезапуску, і за відкритої зміни. Спершу \
                 починає приймати запити новий порт, потім закривається старий; запит, який уже \
                 виконується, завершиться. Нову адресу впишіть у касову програму. Те саме — \
                 команда <span class=\"mono\">prro admin set-listener</span>.</p>"
            )
        }
    };
    format!(
        "<section class=\"card\" id=\"slukhach\"><details><summary><h2>Слухач</h2>\
         <span class=\"now\">{}</span></summary>{body}</details></section>",
        esc(&now)
    )
}

/// `POST /kasa/:fn/nalashtuvannia/slukhach` — `prro admin set-listener`.
pub(super) async fn listener_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, s, f, form| async move {
            let port = listener_port(&form)?;
            let addr = cfg::set_listener_by(
                &s.config,
                &st.inner.main,
                &st.inner.secure,
                &f,
                port,
                actor(),
                st.inner.page_listeners.as_ref(),
            )
            .await
            .map_err(|e| cfg_error_text(&e))?;
            let url = cfg::listener_url(&st.inner.main, &f, addr)
                .await
                .map_err(|e| cfg_error_text(&e))?;
            Ok(format!(
                "Слухач каси: {url} — цю адресу впишіть у касову програму."
            ))
        },
    )
    .await
}

/// The section «Залишок готівки між змінами» of the register's settings page: the two modes as
/// radio buttons, the one in force checked, and the hint ([`cash_carry_hint`]).
pub(super) fn cash_carry_section(base: &str, csrf: &str, mode: CashCarryMode) -> String {
    let checked = |m: CashCarryMode| if m == mode { " checked" } else { "" };
    format!(
        "<section class=\"card\" id=\"zalyshok\"><details><summary>\
         <h2>Залишок готівки між змінами</h2><span class=\"now\">{now}</span></summary>\
         <form method=\"post\" \
         action=\"{base}/zalyshok-hotivky\" class=\"row-form\">{csrf}\
         <fieldset><legend>Залишок готівки між змінами</legend>\
         <label><input type=\"radio\" name=\"mode\" value=\"{carry}\"{carry_checked}> \
         переносити</label>\
         <label><input type=\"radio\" name=\"mode\" value=\"{reset}\"{reset_checked}> \
         обнуляти (як у WebCheck)</label></fieldset>\
         <div><button type=\"submit\">Зберегти</button></div></form>\
         <p class=\"small\">{hint} Те саме — команда <span class=\"mono\">prro admin \
         set-cash-carry</span>.</p></details></section>",
        now = match mode {
            CashCarryMode::Carry => "переносити",
            CashCarryMode::Reset => "обнуляти (як у WebCheck)",
        },
        carry = CashCarryMode::Carry.as_cli_str(),
        reset = CashCarryMode::Reset.as_cli_str(),
        carry_checked = checked(CashCarryMode::Carry),
        reset_checked = checked(CashCarryMode::Reset),
        hint = esc(&cash_carry_hint(mode)),
    )
}

/// The hint under the cash-carry setting: what the mode in force does, and that a change applies
/// from the next shift open.
pub(super) fn cash_carry_hint(mode: CashCarryMode) -> String {
    let now = match mode {
        CashCarryMode::Carry => "нова зміна починається із залишком готівки попередньої зміни",
        CashCarryMode::Reset => {
            "нова зміна починається з нуля, ранкову готівку вносять службовим внесенням"
        }
    };
    format!(
        "Зараз: {now}. Діє з наступного відкриття зміни — уже відкрита зміна лишається із \
         залишком, з яким відкрилася."
    )
}

/// The message after the cash-carry setting was saved.
pub(super) fn cash_carry_saved(mode: CashCarryMode) -> String {
    match mode {
        CashCarryMode::Carry => {
            "Залишок готівки переноситиметься в наступну зміну. Діє з наступного відкриття зміни."
        }
        CashCarryMode::Reset => {
            "Залишок готівки обнулятиметься на початку кожної зміни (як у WebCheck). Діє з \
             наступного відкриття зміни."
        }
    }
    .to_string()
}

/// The refusal of a cash-carry form with no (or an unknown) choice.
pub(super) const CASH_CARRY_NO_CHOICE: &str =
    "Оберіть, що робити із залишком готівки між змінами: переносити чи обнуляти.";

/// `POST /kasa/:fn/nalashtuvannia/zalyshok-hotivky` — `prro admin set-cash-carry`.
pub(super) async fn cash_carry_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, _s, f, form| async move {
            let mode = form
                .get("mode")
                .and_then(|v| CashCarryMode::from_cli_str(v))
                .ok_or_else(|| CASH_CARRY_NO_CHOICE.to_string())?;
            cfg::set_cash_carry_by(&st.inner.main, &f, mode, actor())
                .await
                .map_err(|e| cfg_error_text(&e))?;
            Ok(cash_carry_saved(mode))
        },
    )
    .await
}

/// The section «Шапка чека» of the register's settings page: the five values of the header. While
/// a requisite is empty — what the status calls `HEADER_INCOMPLETE`, by the same predicate — the
/// card is unfolded and names it.
fn header_section(base: &str, csrf: &str, register: &fiscal_number_config::FnConfig) -> String {
    let empty: Vec<&str> = HeaderValues::from(register)
        .empty_fields()
        .into_iter()
        .map(glossary::header_field)
        .collect();
    let (open, now, missing) = if empty.is_empty() {
        let name = esc(register.org_name.as_deref().unwrap_or_default());
        ("", name, String::new())
    } else {
        let names = empty.join(", ");
        (
            " open",
            format!("не заповнено: {names}"),
            notice(
                &format!("Не заповнено: {names}. Чеки і звіти друкуються без цього реквізиту."),
                Tone::Warn,
            ),
        )
    };
    let value = |v: &Option<String>| esc(v.as_deref().unwrap_or_default());
    format!(
        "<section class=\"card\" id=\"shapka\"><details{open}><summary><h2>Шапка чека</h2>\
         <span class=\"now\">{now}</span></summary>{missing}\
         <form method=\"post\" action=\"{base}/shapka\" class=\"stack\">{csrf}\
         <div><label for=\"horg\">Назва підприємства</label>\
         <input id=\"horg\" name=\"org_name\" required value=\"{org}\"></div>\
         <div><label for=\"hpt\">Назва точки</label>\
         <input id=\"hpt\" name=\"point_name\" required value=\"{point}\"></div>\
         <div><label for=\"hadr\">Адреса</label>\
         <input id=\"hadr\" name=\"org_address\" required value=\"{address}\"></div>\
         <div><label for=\"htn\">Податковий номер (ЄДРПОУ / РНОКПП, 8–12 цифр)</label>\
         <input id=\"htn\" name=\"tax_number\" inputmode=\"numeric\" required value=\"{tax}\"></div>\
         <div><label for=\"hvat\">ІПН платника ПДВ (12 цифр; порожньо — не платник ПДВ)</label>\
         <input id=\"hvat\" name=\"vat_payer_inn\" inputmode=\"numeric\" value=\"{vat}\"></div>\
         <div><button type=\"submit\">Зберегти</button></div></form>\
         <p class=\"small\">Діє з наступного документа; видані документи друкуються зі своєю \
         шапкою. Податковий номер та ІПН змінюються лише тоді, коли зміну закрито і всі документи \
         передано в ДПС. Те саме — команда <span class=\"mono\">prro admin set-header</span>.</p>\
         </details></section>",
        org = value(&register.org_name),
        point = value(&register.point_name),
        address = value(&register.org_address),
        tax = esc(&register.tax_number),
        vat = value(&register.vat_payer_inn),
    )
}

/// `POST /kasa/:fn/nalashtuvannia/shapka` — `prro admin set-header`.
pub(super) async fn header_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, _s, f, form| async move {
            let given = |name: &str| form.get(name).cloned();
            let changed = cfg::set_register_header_by(
                &st.inner.main,
                &f,
                HeaderChange {
                    org_name: given("org_name"),
                    point_name: given("point_name"),
                    address: given("org_address"),
                    tax_number: given("tax_number"),
                    vat_number: given("vat_payer_inn"),
                },
                actor(),
            )
            .await
            .map_err(|e| cfg_error_text(&e))?;
            Ok(if changed {
                "Шапку чека збережено. Діє з наступного документа."
            } else {
                "Шапка чека вже така — нічого не змінено."
            }
            .to_string())
        },
    )
    .await
}

/// A rounding mode of the cash console in a few words.
fn cash_rounding_words(mode: CashRoundingMode) -> &'static str {
    match mode {
        CashRoundingMode::Ten => "до 10 копійок",
        CashRoundingMode::Fifty => "до 50 копійок",
        CashRoundingMode::None => "не заокруглювати",
    }
}

/// The section «Заокруглення готівки» of the register's settings page: the three modes as radio
/// buttons, each with the coins it is for, the one in force checked.
pub(super) fn cash_rounding_section(base: &str, csrf: &str, mode: CashRoundingMode) -> String {
    let choices: String = CashRoundingMode::ALL
        .into_iter()
        .map(|m| {
            format!(
                "<label><input type=\"radio\" name=\"mode\" value=\"{}\"{}> {} — {}</label>",
                m.as_cli_str(),
                if m == mode { " checked" } else { "" },
                cash_rounding_words(m),
                match m {
                    CashRoundingMode::Ten => {
                        "монети по 10 копійок є, дрібніших немає (1–4 — униз, 5–9 — угору)"
                    }
                    CashRoundingMode::Fifty => {
                        "монет по 10 копійок немає (1–24 і 51–74 — униз, 25–49 і 75–99 — угору)"
                    }
                    CashRoundingMode::None => "решту дають до копійки",
                }
            )
        })
        .collect();
    format!(
        "<section class=\"card\" id=\"zaokruhlennia\"><details><summary>\
         <h2>Заокруглення готівки в касі-консолі</h2><span class=\"now\">{now}</span></summary>\
         <form method=\"post\" action=\"{base}/zaokruhlennia\" class=\"row-form\">{csrf}\
         <fieldset><legend>Яка решта є в касі</legend>{choices}</fieldset>\
         <div><button type=\"submit\">Зберегти</button></div></form>\
         <p class=\"small\">Діє з наступного чека каси-консолі; касова програма заокруглює свої \
         чеки сама. Повне повернення заокругленого чека — на суму, яку за ним сплатили. Те саме — \
         команда <span class=\"mono\">prro admin set-cash-rounding</span>.</p></details></section>",
        now = cash_rounding_words(mode),
    )
}

/// The message after the cash-rounding setting was saved.
pub(super) fn cash_rounding_saved(mode: CashRoundingMode) -> String {
    match mode {
        CashRoundingMode::Ten => {
            "Каса-консоль заокруглюватиме готівку до 10 копійок. Діє з наступного чека."
        }
        CashRoundingMode::Fifty => {
            "Каса-консоль заокруглюватиме готівку до 50 копійок. Діє з наступного чека."
        }
        CashRoundingMode::None => "Каса-консоль не заокруглюватиме готівку. Діє з наступного чека.",
    }
    .to_string()
}

/// The refusal of a cash-rounding form with no (or an unknown) choice.
pub(super) const CASH_ROUNDING_NO_CHOICE: &str =
    "Оберіть, як заокруглювати готівку: до 10 копійок, до 50 копійок чи не заокруглювати.";

/// `POST /kasa/:fn/nalashtuvannia/zaokruhlennia` — `prro admin set-cash-rounding`.
pub(super) async fn cash_rounding_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, _s, f, form| async move {
            let mode = form
                .get("mode")
                .and_then(|v| CashRoundingMode::from_cli_str(v))
                .ok_or_else(|| CASH_ROUNDING_NO_CHOICE.to_string())?;
            cfg::set_cash_rounding_by(&st.inner.main, &f, mode, actor())
                .await
                .map_err(|e| cfg_error_text(&e))?;
            Ok(cash_rounding_saved(mode))
        },
    )
    .await
}

/// When the setting «Продаж підакцизних товарів дозволено» may be turned on, and why it matters
/// (operator decision 2026-12-16; Law № 3817-IX art. 34 — the licensees' register lists the
/// registers' fiscal numbers; art. 73 part 2 point 23 — the fine).
pub(super) const EXCISE_SALE_EXPLANATION: &str =
    "Вмикайте лише тоді, коли фіскальний номер цієї каси внесено до ліцензії (Єдиний реєстр \
     ліцензіатів), або коли магазин продає лише підакцизні товари, для яких ліцензія не потрібна \
     (вино без додавання спирту): з 01.01.2027 за продаж через касу, якої немає в цьому реєстрі, — \
     штраф 200 % вартості товару, щонайменше 85 мінімальних заробітних плат.";

/// When «Продаж лише цілими пляшками» is for (operator rulings 2026-12-16): a SHOP that sells by
/// the PIECE (the quantity is bottles). A venue that sells by VOLUME (a restaurant: the quantity is
/// litres) leaves it off — there the number of bottles cannot be told from the quantity.
pub(super) const WHOLE_BOTTLES_EXPLANATION: &str =
    "Вмикайте для магазину, що продає поштучно (кількість = пляшки). Заклад, що продає за \
     об’ємом (ресторан: кількість = літри), залишає вимкненим. Увімкнено: кожен рядок з \
     акцизними марками — ціла кількість і стільки марок, скільки пляшок.";

/// One yes / no radio pair of the section.
fn yes_no(name: &str, legend: &str, on: bool) -> String {
    let checked = |v: bool| if v == on { " checked" } else { "" };
    format!(
        "<fieldset><legend>{legend}</legend>\
         <label><input type=\"radio\" name=\"{name}\" value=\"{yes}\"{yes_checked}> так</label>\
         <label><input type=\"radio\" name=\"{name}\" value=\"{no}\"{no_checked}> ні</label>\
         </fieldset>",
        legend = esc(legend),
        yes = excise_sale_settings::as_cli_str(true),
        no = excise_sale_settings::as_cli_str(false),
        yes_checked = checked(true),
        no_checked = checked(false),
    )
}

/// The section «Продаж підакцизних товарів» of the register's settings page: its two settings as
/// yes / no radio pairs, the values in force checked, when each may be turned on
/// ([`EXCISE_SALE_EXPLANATION`], [`WHOLE_BOTTLES_EXPLANATION`]), and the hint
/// ([`excise_sale_hint`]).
pub(super) fn excise_sale_section(
    base: &str,
    csrf: &str,
    settings: excise_sale_settings::ExciseSaleSettings,
) -> String {
    format!(
        "<h2>Продаж підакцизних товарів</h2><div class=\"card\"><form method=\"post\" \
         action=\"{base}/aktsyz\" class=\"row-form\">{csrf}{allowed}\
         <p class=\"small\">{explanation}</p>{whole}\
         <p class=\"small\">{whole_explanation}</p>\
         <div><button type=\"submit\">Зберегти</button></div></form>\
         <p class=\"small\">{hint} Те саме — команда <span class=\"mono\">prro admin \
         set-excise-sale</span>.</p></div>",
        allowed = yes_no(
            "allowed",
            "Продаж підакцизних товарів дозволено",
            settings.allowed
        ),
        explanation = esc(EXCISE_SALE_EXPLANATION),
        whole = yes_no(
            "whole_bottles",
            "Продаж лише цілими пляшками (сувора перевірка акцизних марок)",
            settings.whole_units_only
        ),
        whole_explanation = esc(WHOLE_BOTTLES_EXPLANATION),
        hint = esc(&excise_sale_hint(settings)),
    )
}

/// The hint under the excise-sale settings: what the values in force do.
pub(super) fn excise_sale_hint(settings: excise_sale_settings::ExciseSaleSettings) -> String {
    let sale = if settings.allowed {
        "продаж товарів підакцизних податкових груп дозволено; кожен такий рядок — з кодом \
         УКТ ЗЕД"
    } else {
        "продаж товарів підакцизних податкових груп не проводиться; повернення — з кодом УКТ ЗЕД"
    };
    let stamps = if settings.whole_units_only {
        "акцизні марки перевіряються суворо (продаж поштучно: марка на кожну пляшку)"
    } else {
        "кількість акцизних марок не перевіряється (продаж порціями можливий)"
    };
    format!(
        "Зараз: {sale}; {stamps}. На кожній касі акцизна марка — 4 латинські літери та 6 цифр і \
         лише один раз у чеку."
    )
}

/// The message after the excise-sale settings were saved.
pub(super) fn excise_sale_saved(settings: excise_sale_settings::ExciseSaleSettings) -> String {
    let sale = if settings.allowed {
        "Продаж підакцизних товарів дозволено (кожен такий рядок — з кодом УКТ ЗЕД)."
    } else {
        "Продаж підакцизних товарів заборонено: продаж товарів підакцизних груп відхилятиметься."
    };
    let stamps = if settings.whole_units_only {
        "Продаж лише цілими пляшками: увімкнено."
    } else {
        "Продаж лише цілими пляшками: вимкнено."
    };
    format!("{sale} {stamps}")
}

/// The refusal of an excise-sale form with no (or an unknown) choice.
pub(super) const EXCISE_SALE_NO_CHOICE: &str =
    "Оберіть, чи дозволено касі продаж підакцизних товарів: так чи ні.";

/// `POST /kasa/:fn/nalashtuvannia/aktsyz` — `prro admin set-excise-sale`: each of the two
/// settings the form carries (a value not sent keeps the stored one).
pub(super) async fn excise_sale_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, _s, f, form| async move {
            let value = |name: &str| {
                form.get(name)
                    .map(|v| {
                        excise_sale_settings::from_cli_str(v)
                            .ok_or_else(|| EXCISE_SALE_NO_CHOICE.to_string())
                    })
                    .transpose()
            };
            let (allowed, whole_units_only) = (value("allowed")?, value("whole_bottles")?);
            if allowed.is_none() && whole_units_only.is_none() {
                return Err(EXCISE_SALE_NO_CHOICE.to_string());
            }
            cfg::set_excise_sale_by(&st.inner.main, &f, allowed, whole_units_only, actor())
                .await
                .map_err(|e| cfg_error_text(&e))?;
            let now = excise_sale_settings::get(&st.inner.main, &f)
                .await
                .map_err(|e| {
                    tracing::error!(target: "prro::admin_ui", error = %e, "excise sale read back");
                    "Збережено; не вдалося прочитати налаштування — оновіть сторінку.".to_string()
                })?;
            Ok(excise_sale_saved(now))
        },
    )
    .await
}

/// The audit event of a change of a register's print settings.
pub const PRINT_SETTINGS_AUDIT_EVENT: &str = "ADMIN_FN_PRINT_SETTINGS_SET";

fn footer_error_text(e: print_settings::FooterError) -> String {
    use print_settings::FooterError as E;
    match e {
        E::TooManyLines => format!(
            "Текст унизу чека — не більше {} рядків.",
            print_settings::FOOTER_MAX_LINES
        ),
        E::LineTooLong { line } => format!(
            "Рядок {line} тексту внизу чека довший за {} символів.",
            print_settings::FOOTER_MAX_LINE_CHARS
        ),
        E::ControlCharacter { line } => {
            format!("Рядок {line} тексту внизу чека містить службовий символ (табуляцію тощо).")
        }
    }
}

/// `POST /kasa/:fn/nalashtuvannia/druk` — the register's print settings (receipt printing B1):
/// paper, auto-print from the console, the card-slip block, the footer. Checked first, then
/// written with its audit row in ONE short `BEGIN IMMEDIATE` transaction; a refused form writes
/// nothing.
pub(super) async fn print_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, _s, f, form| async move {
            let paper = form
                .get("paper")
                .and_then(|v| super::print::parse_paper(v))
                .ok_or_else(|| "Оберіть ширину паперу: 57 або 80 мм.".to_string())?;
            let footer_text =
                print_settings::normalise_footer(form.get("footer").map_or("", String::as_str))
                    .map_err(footer_error_text)?;
            let infrastructure = |e: &dyn std::fmt::Display| {
                tracing::error!(target: "prro::admin_ui", error = %e, "print settings change failed");
                "Не вдалося зберегти — подробиці в журналі служби.".to_string()
            };
            match fiscal_number_config::get(&st.inner.main, &f).await {
                Ok(Some(_)) => {}
                Ok(None) => return Err(format!("Каси {f} у шлюзі немає.")),
                Err(e) => return Err(infrastructure(&e)),
            }
            let previous = print_settings::get(&st.inner.main, &f)
                .await
                .map_err(|e| infrastructure(&e))?;
            let new = print_settings::StoredPrintSettings {
                paper,
                console_auto_print: form.contains_key("console_auto_print"),
                show_slip: form.contains_key("show_slip"),
                footer_text,
                updated_at: None,
            };
            let view = |s: &print_settings::StoredPrintSettings| {
                serde_json::json!({
                    "paper_width_mm": print_settings::paper_mm(s.paper),
                    "console_auto_print": s.console_auto_print,
                    "show_slip": s.show_slip,
                    "footer_text": s.footer_text,
                })
            };
            let payload = serde_json::json!({
                "fiscal_number": f,
                "previous": previous.updated_at.as_ref().map(|_| view(&previous)),
                "new": view(&new),
            })
            .to_string();
            let updated_at = super::pages::now(&st).to_rfc3339();
            crate::db::tx::with_immediate(&st.inner.main, move |tx| {
                Box::pin(async move {
                    print_settings::upsert(tx, &f, &new, &updated_at).await?;
                    audit_log::append_tx(
                        tx,
                        "operator",
                        &f,
                        PRINT_SETTINGS_AUDIT_EVENT,
                        Severity::Info,
                        Some(AUDIT_ACTOR),
                        Some(&payload),
                    )
                    .await?;
                    Ok::<(), anyhow::Error>(())
                })
            })
            .await
            .map_err(|e| infrastructure(&e))?;
            Ok("Налаштування друку збережено. Діють одразу.".to_string())
        },
    )
    .await
}

/// `POST /kasa/:fn/nalashtuvannia/podatky` — `prro admin add-tax-group`.
pub(super) async fn tax_add(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, _s, f, form| async move {
            let get = |k: &str| form.get(k).map(String::as_str);
            let tx_num = forms::int(get("tx_num"), "№ групи")?.ok_or("Вкажіть № групи.")?;
            let args = AddTaxGroupArgs {
                fn_id: f,
                tx_num,
                letter: form.get("letter").cloned().unwrap_or_default(),
                dtpr: forms::number(get("dtpr"), "Акциз / збір, %")?.unwrap_or(0.0),
                txpr: forms::number(get("txpr"), "ПДВ, %")?.unwrap_or(0.0),
                txal: forms::int(get("txal"), "Алгоритм (TXAL)")?.unwrap_or(0),
            };
            cfg::add_tax_group_by(&st.inner.main, &st.inner.secure, args, actor())
                .await
                .map_err(|e| cfg_error_text(&e))?;
            Ok(format!("Податкову групу № {tx_num} додано."))
        },
    )
    .await
}

/// `POST /kasa/:fn/nalashtuvannia/podatky/:tx` — `prro admin update-tax-rate`.
pub(super) async fn tax_change(
    State(st): State<AdminUiState>,
    Path((fiscal_number, tx_num)): Path<(String, i64)>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        move |st, _s, f, form| async move {
            let get = |k: &str| form.get(k).map(String::as_str);
            cfg::update_tax_rate_by(
                &st.inner.main,
                &st.inner.secure,
                &f,
                tx_num,
                forms::number(get("dtpr"), "Акциз / збір, %")?,
                forms::number(get("txpr"), "ПДВ, %")?,
                forms::int(get("txal"), "Алгоритм (TXAL)")?,
                actor(),
            )
            .await
            .map_err(|e| cfg_error_text(&e))?;
            Ok(format!("Ставки групи № {tx_num} змінено."))
        },
    )
    .await
}

/// `POST /kasa/:fn/nalashtuvannia/podatky/:tx/vydalyty` — `prro admin remove-tax-group`.
pub(super) async fn tax_remove(
    State(st): State<AdminUiState>,
    Path((fiscal_number, tx_num)): Path<(String, i64)>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        move |st, _s, f, _form| async move {
            cfg::remove_tax_group_by(&st.inner.main, &st.inner.secure, &f, tx_num, actor())
                .await
                .map_err(|e| cfg_error_text(&e))?;
            Ok(format!("Податкову групу № {tx_num} видалено."))
        },
    )
    .await
}

/// The registers whose payment forms 1–4 a listener depends on.
async fn rs2_fns(st: &AdminUiState, s: &AdminSettings) -> Result<HashSet<String>, String> {
    cfg::rs2_fns(&s.config, &st.inner.main)
        .await
        .map_err(|e| cfg_error_text(&e))
}

/// `POST /kasa/:fn/nalashtuvannia/oplaty` — `prro admin add-payment`.
pub(super) async fn pay_add(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, s, f, form| async move {
            let idx = forms::int(form.get("pay_index").map(String::as_str), "№")?
                .ok_or("Вкажіть № форми оплати.")?;
            let name = form.get("name").cloned().unwrap_or_default();
            cfg::add_payment_method_by(
                &st.inner.main,
                &st.inner.secure,
                &rs2_fns(&st, &s).await?,
                &f,
                idx,
                &name,
                form.contains_key("cash"),
                actor(),
            )
            .await
            .map_err(|e| cfg_error_text(&e))?;
            Ok(format!("Форму оплати № {idx} додано."))
        },
    )
    .await
}

/// `POST /kasa/:fn/nalashtuvannia/oplaty/:idx` — `prro admin update-payment`.
pub(super) async fn pay_change(
    State(st): State<AdminUiState>,
    Path((fiscal_number, idx)): Path<(String, i64)>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        move |st, s, f, form| async move {
            let name = form.get("name").cloned().unwrap_or_default();
            cfg::update_payment_method_by(
                &st.inner.main,
                &st.inner.secure,
                &rs2_fns(&st, &s).await?,
                &f,
                idx,
                Some(&name),
                Some(form.contains_key("cash")),
                actor(),
            )
            .await
            .map_err(|e| cfg_error_text(&e))?;
            Ok(format!("Форму оплати № {idx} змінено."))
        },
    )
    .await
}

/// `POST /kasa/:fn/nalashtuvannia/oplaty/:idx/vydalyty` — `prro admin remove-payment`.
pub(super) async fn pay_remove(
    State(st): State<AdminUiState>,
    Path((fiscal_number, idx)): Path<(String, i64)>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        move |st, s, f, _form| async move {
            cfg::remove_payment_method_by(
                &st.inner.main,
                &st.inner.secure,
                &rs2_fns(&st, &s).await?,
                &f,
                idx,
                actor(),
            )
            .await
            .map_err(|e| cfg_error_text(&e))?;
            Ok(format!("Форму оплати № {idx} видалено."))
        },
    )
    .await
}

/// `POST /kasa/:fn/nalashtuvannia/prapory` — `prro admin set-flag`.
pub(super) async fn flag_set(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    change(
        st,
        fiscal_number,
        headers,
        form,
        |st, _s, f, form| async move {
            let name = form.get("name").cloned().unwrap_or_default();
            let value = form.get("value").cloned().unwrap_or_default();
            cfg::set_flag_by(&st.inner.main, &st.inner.secure, &f, &name, &value, actor())
                .await
                .map_err(|e| cfg_error_text(&e))?;
            Ok(format!("Прапорець «{}» встановлено.", name.trim()))
        },
    )
    .await
}

// ───────────────────────────── a new register ─────────────────────────────

/// What "Заповнити з ДПС" put into the "Нова каса" form (`dps_fill`); empty — a blank form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
///
/// The mode is only PRE-SELECTED (from the tax service's `Testing` flag, `dps_fill`): the
/// operator may change it, and the choice stands.
pub(super) struct Prefill {
    pub fiscal_number: String,
    pub tax_number: String,
    /// The mode pre-selected in the form; `None` — none (the operator chooses).
    pub mode: Option<FiscalMode>,
    pub vat_payer_inn: String,
    pub org_name: String,
    pub point_name: String,
    pub org_address: String,
    /// Filled from the tax service's production directory: the form carries
    /// [`super::dps_fill::FROM_DPS_FIELD`] (and the flag, [`super::dps_fill::TESTING_FIELD`]),
    /// for the warnings of the result page.
    pub from_dps: bool,
    /// The production directory's `Testing` flag of the picked register, when it came.
    pub dps_testing: Option<bool>,
}

/// The label of the listener's port on both "Нова каса" forms, in their folded part.
pub(super) const LISTENER_PORT_LABEL: &str =
    "Порт для касової програми (порожньо — шлюз сам візьме вільний)";

/// `codes` — the gateway's offline-code numbers, the ones in force for a new register.
pub(super) fn register_form(
    sess: &Session,
    p: &Prefill,
    codes: &auto_replenish::Settings,
) -> String {
    let mut from_dps = String::new();
    if p.from_dps {
        from_dps.push_str(&format!(
            "<input type=\"hidden\" name=\"{}\" value=\"1\">",
            super::dps_fill::FROM_DPS_FIELD
        ));
        if let Some(testing) = p.dps_testing {
            from_dps.push_str(&format!(
                "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
                super::dps_fill::TESTING_FIELD,
                u8::from(testing)
            ));
        }
    }
    let checked = |mode: FiscalMode| {
        if p.mode == Some(mode) {
            " checked"
        } else {
            ""
        }
    };
    let (test_checked, prod_checked) = (checked(FiscalMode::Test), checked(FiscalMode::Prod));
    let auto_replenish::CodesInForce { min, batch: max } =
        auto_replenish::codes_in_force(codes, 0, 0);
    let hint = codes_hint(codes);
    format!(
        "<div class=\"card\"><form method=\"post\" action=\"/nova-kasa\" class=\"stack\">{}{from_dps}\
         <div><label for=\"fn\">Фіскальний номер каси (10 цифр)</label>\
         <input id=\"fn\" name=\"fn\" inputmode=\"numeric\" required value=\"{}\"></div>\
         <div><label for=\"tn\">Податковий номер (ЄДРПОУ / РНОКПП, 8–12 цифр)</label>\
         <input id=\"tn\" name=\"tax_number\" inputmode=\"numeric\" required value=\"{}\"></div>\
         <fieldset><legend>Режим каси</legend>\
         <label><input type=\"radio\" name=\"fiscal_mode\" value=\"test\" required{test_checked}> \
         тестова (демо-сервер ДПС)</label>\
         <label><input type=\"radio\" name=\"fiscal_mode\" value=\"prod\"{prod_checked}> фіскальна</label>\
         </fieldset>\
         <div><label for=\"vat\">ІПН платника ПДВ (12 цифр; порожньо — не платник ПДВ)</label>\
         <input id=\"vat\" name=\"vat_payer_inn\" inputmode=\"numeric\" value=\"{}\"></div>\
         <div><label for=\"org\">Назва платника</label>\
         <input id=\"org\" name=\"org_name\" value=\"{}\" required></div>\
         <div><label for=\"pt\">Назва точки</label>\
         <input id=\"pt\" name=\"point_name\" value=\"{}\" required></div>\
         <div><label for=\"adr\">Адреса</label>\
         <input id=\"adr\" name=\"org_address\" value=\"{}\" required></div>\
         <div><label><input type=\"checkbox\" name=\"offline_enabled\" value=\"1\" checked> \
         Каса може працювати офлайн</label></div>\
         <div><label for=\"omin\">Мінімум вільних офлайн-кодів</label>\
         <input id=\"omin\" name=\"min_offline_codes\" inputmode=\"numeric\" value=\"{min}\"></div>\
         <div><label for=\"omax\">Скільки кодів просити</label>\
         <input id=\"omax\" name=\"max_offline_codes\" inputmode=\"numeric\" value=\"{max}\">\
         <p class=\"small\">{hint}</p></div>\
         <details><summary>Додатково</summary><div><label for=\"lport\">{LISTENER_PORT_LABEL}</label>\
         <input id=\"lport\" name=\"listener_port\" inputmode=\"numeric\" value=\"\"></div></details>\
         <div><button type=\"submit\">Додати касу</button></div></form></div>",
        csrf_field(sess),
        esc(&p.fiscal_number),
        esc(&p.tax_number),
        esc(&p.vat_payer_inn),
        esc(&p.org_name),
        esc(&p.point_name),
        esc(&p.org_address),
    )
}

/// The "Нова каса" page: `top` (a message, or the key's registers from the tax service), the
/// form (filled with `prefill`), then "Заповнити з ДПС" ([`super::dps_fill`]). Not `ok` — a
/// refusal (`400`).
pub(super) async fn new_register_page(
    st: &AdminUiState,
    sess: &Session,
    top: &str,
    prefill: &Prefill,
    ok: bool,
) -> Response {
    let Some(s) = st.inner.settings.as_ref() else {
        return unavailable(st, sess).await;
    };
    let keys = match super::dps_fill::known_keys(&st.inner.secure).await {
        Ok(k) => k,
        Err(e) => return internal_error("operators", &e),
    };
    let body = format!(
        "<h1>Нова каса</h1>{top}{}{}",
        register_form(sess, prefill, &s.config.offline.auto_replenish()),
        super::dps_fill::card(sess, &keys)
    );
    let mut resp =
        signed_in_page_in(st, sess, Section::NewRegister, "Нова каса", false, &body).await;
    if !ok && resp.status() == StatusCode::OK {
        *resp.status_mut() = StatusCode::BAD_REQUEST;
    }
    resp
}

/// `GET /nova-kasa`.
pub(super) async fn new_register_form(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if st.inner.settings.is_none() {
        return unavailable(&st, &sess).await;
    }
    // The guided «Нова каса» (`new_register`), the flat form folded on its first page.
    super::new_register::start(&st, &sess).await
}

/// Where the cash-register program reaches register `fiscal_number`, as page HTML: its
/// listener's address — the config file's or the one made here — or the way to make one.
pub(super) async fn listener_note(
    st: &AdminUiState,
    s: &AdminSettings,
    fiscal_number: &str,
) -> String {
    let f = esc(fiscal_number);
    let set = match page_listeners::load(&s.config, &st.inner.main).await {
        Ok(set) => set,
        Err(e) => {
            tracing::error!(target: "prro::admin_ui", error = %e, "register_listeners");
            return notice(
                "Слухачів каси не вдалося прочитати — подробиці в журналі служби.",
                Tone::Warn,
            );
        }
    };
    let Some(l) = set.rest_for(fiscal_number) else {
        return format!(
            "<p class=\"banner warn\">Для каси {f} немає слухача: запити від касової програми \
             до неї не надходитимуть. <a href=\"/kasa/{f}/nalashtuvannia#slukhach\">Створити \
             слухача →</a></p>"
        );
    };
    format!(
        "{}<p>Адреса для касової програми: <span class=\"mono\">{}</span> (слухач каси{}). \
         Він почне приймати запити, щойно шлюз підніме касу. Порт можна змінити в \
         <a href=\"/kasa/{f}/nalashtuvannia#slukhach\">налаштуваннях каси</a>.</p>",
        listener_trouble(st, fiscal_number),
        esc(&l.url()),
        if l.page_made { "" } else { " з prro.toml" },
    )
}

/// The banner of a register added without its listener; empty when it has one.
pub(super) fn listener_not_made(added: &cfg::AddedListener) -> String {
    match added {
        cfg::AddedListener::NotMade(e) => notice(
            &format!(
                "Касу додано, але слухача для неї не створено. {}",
                cfg_error_text(e)
            ),
            Tone::Warn,
        ),
        _ => String::new(),
    }
}

/// `POST /nova-kasa` — `prro admin add-fn`.
pub(super) async fn new_register_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let fiscal_number = form
        .get("fn")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let outcome: Result<(FiscalMode, cfg::AddedListener), String> = async {
        let get = |k: &str| form.get(k).map(String::as_str);
        let min = forms::int(get("min_offline_codes"), "Мінімум вільних офлайн-кодів")?;
        let max = forms::int(get("max_offline_codes"), "Скільки кодів просити")?;
        let (min_offline_codes, max_offline_codes) = stored_codes(
            &s.config.offline.auto_replenish(),
            min.unwrap_or(0),
            max.unwrap_or(0),
        );
        let args = AddFnArgs {
            fiscal_number: fiscal_number.clone(),
            tax_number: form
                .get("tax_number")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            fiscal_mode: form.get("fiscal_mode").cloned().unwrap_or_default(),
            vat_payer_inn: forms::opt(&form, "vat_payer_inn"),
            org_name: forms::opt(&form, "org_name"),
            point_name: forms::opt(&form, "point_name"),
            org_address: forms::opt(&form, "org_address"),
            no_offline: !form.contains_key("offline_enabled"),
            national_check: false,
            tsp: false,
            min_offline_codes,
            max_offline_codes,
        };
        let new = args.into_new_fn_config().map_err(|e| cfg_error_text(&e))?;
        let mode = new.fiscal_mode;
        let port = listener_port(&form)?;
        let _changing = begin_change(&st, s).await?;
        let listener = cfg::add_fn_with_listener_by(
            &s.config,
            &st.inner.main,
            &st.inner.secure,
            &new,
            port,
            actor(),
            st.inner.page_listeners.as_ref(),
        )
        .await
        .map_err(|e| cfg_error_text(&e))?;
        Ok((mode, listener))
    }
    .await;
    match outcome {
        Ok((mode, listener)) => {
            let f = esc(&fiscal_number);
            // Filled from the production directory and added as "тестова": a warning only —
            // the operator's choice stands.
            let mut added = notice(&format!("Касу {fiscal_number} додано."), Tone::Ok);
            added.push_str(&listener_not_made(&listener));
            for warning in super::dps_fill::add_warnings(&form, &fiscal_number, mode) {
                added.push_str(&notice(&warning, Tone::Warn));
            }
            let body = format!(
                "<h1>Касу додано</h1>{}\
                 <div class=\"card\"><p>Каса {f} — {}.</p>{}\
                 <p>Далі додайте касира з його ключем. Щойно в каси буде касир, ключ якого \
                 відкривається, шлюз підніме її сам за кілька секунд — без перезапуску. Якщо \
                 цього не станеться, причину видно в журналі каси.</p>\
                 <p class=\"pager\"><a href=\"/kasa/{f}/kasyr\">Додати касира →</a>\
                 <a href=\"/kasa/{f}/nalashtuvannia\">Налаштування каси →</a></p></div>",
                added,
                badge(
                    match mode {
                        FiscalMode::Test => "тестова",
                        FiscalMode::Prod => "фіскальна",
                    },
                    match mode {
                        FiscalMode::Test => Tone::Info,
                        FiscalMode::Prod => Tone::Neutral,
                    }
                ),
                listener_note(&st, s, &fiscal_number).await,
            );
            signed_in_page_in(
                &st,
                &sess,
                Section::NewRegister,
                "Касу додано",
                false,
                &body,
            )
            .await
        }
        Err(m) => {
            new_register_page(
                &st,
                &sess,
                &notice(&m, Tone::Bad),
                &Prefill::default(),
                false,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cash_carry_section_checks_the_mode_in_force_and_posts_both_choices() {
        for (mode, checked, unchecked) in [
            (CashCarryMode::Carry, "carry", "reset"),
            (CashCarryMode::Reset, "reset", "carry"),
        ] {
            let html = cash_carry_section("/kasa/4000000055/nalashtuvannia", "<csrf/>", mode);
            assert!(
                html.contains("<h2>Залишок готівки між змінами</h2>"),
                "{html}"
            );
            assert!(
                html.contains("action=\"/kasa/4000000055/nalashtuvannia/zalyshok-hotivky\""),
                "{html}"
            );
            assert!(html.contains("<csrf/>"), "the form carries its CSRF field");
            assert!(
                html.contains(&format!("value=\"{checked}\" checked>")),
                "{mode:?} checked: {html}"
            );
            assert!(
                html.contains(&format!("value=\"{unchecked}\">")),
                "the other choice unchecked: {html}"
            );
            assert_eq!(html.matches(" checked").count(), 1, "{html}");
            assert!(html.contains("> переносити</label>"), "{html}");
            assert!(
                html.contains("> обнуляти (як у WebCheck)</label>"),
                "{html}"
            );
            assert!(html.contains("prro admin set-cash-carry"), "{html}");
            assert!(html.contains(&esc(&cash_carry_hint(mode))), "{html}");
            let now = match mode {
                CashCarryMode::Carry => "переносити",
                CashCarryMode::Reset => "обнуляти (як у WebCheck)",
            };
            assert!(
                html.contains(&format!(
                    "<summary><h2>Залишок готівки між змінами</h2><span class=\"now\">{now}</span>\
                     </summary>"
                )),
                "the mode in force on the folded line: {html}"
            );
        }
    }

    #[test]
    fn the_cash_carry_hint_says_what_the_mode_does_and_that_it_applies_from_the_next_shift() {
        let carry = cash_carry_hint(CashCarryMode::Carry);
        let reset = cash_carry_hint(CashCarryMode::Reset);
        assert_eq!(
            carry,
            "Зараз: нова зміна починається із залишком готівки попередньої зміни. Діє з \
             наступного відкриття зміни — уже відкрита зміна лишається із залишком, з яким \
             відкрилася."
        );
        assert_eq!(
            reset,
            "Зараз: нова зміна починається з нуля, ранкову готівку вносять службовим внесенням. \
             Діє з наступного відкриття зміни — уже відкрита зміна лишається із залишком, з яким \
             відкрилася."
        );
    }

    #[test]
    fn the_cash_carry_saved_message_names_the_mode_and_the_next_shift() {
        assert_eq!(
            cash_carry_saved(CashCarryMode::Carry),
            "Залишок готівки переноситиметься в наступну зміну. Діє з наступного відкриття зміни."
        );
        assert_eq!(
            cash_carry_saved(CashCarryMode::Reset),
            "Залишок готівки обнулятиметься на початку кожної зміни (як у WebCheck). Діє з \
             наступного відкриття зміни."
        );
        assert_eq!(
            CASH_CARRY_NO_CHOICE,
            "Оберіть, що робити із залишком готівки між змінами: переносити чи обнуляти."
        );
    }

    /// The hint under the excise-sale section, for each of the four combinations of the two
    /// settings in force: the sale of excise groups carried out or not (a return needs the УКТ ЗЕД
    /// code either way), stamps counted strictly (by the piece) or not (portions possible), and
    /// on every register the stamp's shape and once per receipt.
    #[test]
    fn the_excise_sale_hint_says_what_each_setting_in_force_does() {
        let hint = |allowed: bool, whole_units_only: bool| {
            excise_sale_hint(excise_sale_settings::ExciseSaleSettings {
                allowed,
                whole_units_only,
            })
        };
        assert_eq!(
            hint(false, false),
            "Зараз: продаж товарів підакцизних податкових груп не проводиться; повернення — з \
             кодом УКТ ЗЕД; кількість акцизних марок не перевіряється (продаж порціями можливий). \
             На кожній касі акцизна марка — 4 латинські літери та 6 цифр і лише один раз у чеку."
        );
        assert_eq!(
            hint(true, false),
            "Зараз: продаж товарів підакцизних податкових груп дозволено; кожен такий рядок — з \
             кодом УКТ ЗЕД; кількість акцизних марок не перевіряється (продаж порціями можливий). \
             На кожній касі акцизна марка — 4 латинські літери та 6 цифр і лише один раз у чеку."
        );
        assert_eq!(
            hint(false, true),
            "Зараз: продаж товарів підакцизних податкових груп не проводиться; повернення — з \
             кодом УКТ ЗЕД; акцизні марки перевіряються суворо (продаж поштучно: марка на кожну \
             пляшку). На кожній касі акцизна марка — 4 латинські літери та 6 цифр і лише один раз \
             у чеку."
        );
        assert_eq!(
            hint(true, true),
            "Зараз: продаж товарів підакцизних податкових груп дозволено; кожен такий рядок — з \
             кодом УКТ ЗЕД; акцизні марки перевіряються суворо (продаж поштучно: марка на кожну \
             пляшку). На кожній касі акцизна марка — 4 латинські літери та 6 цифр і лише один раз \
             у чеку."
        );
        assert_eq!(
            hint(false, false),
            excise_sale_hint(excise_sale_settings::ExciseSaleSettings::DEFAULT),
            "no row: the defaults' hint"
        );
    }
}
