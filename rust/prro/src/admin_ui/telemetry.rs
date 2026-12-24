//! "Надсилання розробнику" on the "Шлюз" page (two checkboxes, both off by default), the page
//! "Що надсилається" (in words: what is and is not sent at each level; the installation id;
//! the LAST report exactly as it left), and "Повідомити про проблему" on the journal page.
//!
//! The switch is [`crate::telemetry::consent::set_level`] — the one `prro admin telemetry`
//! calls; every change is audited (actor [`super::AUDIT_ACTOR`]). Every POST passes the
//! page's guards (session, CSRF token, Origin / Referer, Host).

use std::collections::HashMap;

use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};

use super::html::{esc, Section};
use super::pages::{internal_error, session, signed_in_page_in, to_login};
use super::AdminUiState;
use crate::telemetry::consent;

/// What each level sends, in words (the page and the checkboxes' captions).
pub const LEVEL1_SENDS: &str = "Статистика та помилки: те, що друкує заголовок чека, — назва \
     і податковий номер підприємства (код ЄДРПОУ, а для ФОП — реєстраційний номер облікової \
     картки платника податків), назва та адреса торгової точки, номери фіскальних кас; стан кас \
     (режим, зміна — \
     коли відкрита і скільки триває, вільні офлайн-коди, офлайн-час за місяць, утримані \
     документи); налаштування кожної каси (чи дозволено продаж підакцизних товарів, чи продаж \
     лише цілими пляшками, чи переходить готівка до наступної зміни, чи знято обмеження часу \
     офлайн, чи шлюз сам запитує офлайн-коди) і скільки в неї касирів із ключем — лише кількість; \
     перебіг кожної роботи офлайн (коли зник і повернувся зв'язок, коли передано \
     документи, скільки документів і в якому стані; хто і до якого часу тримає касу в офлайні; \
     що вийшло з останньої команди збирача про офлайн); лічильники документів, \
     відмов і помилок податкової за кодами; журнал проблем (вид, код, скільки разів, коли), а для \
     проблеми з документом — його локальний та фіскальний номер; аварії шлюзу (місце в коді, без \
     тексту) та місця в коді, що писали помилки в журнал роботи; пам'ять, диски, розмір бази; \
     операційна система, процесор, пам'ять комп'ютера; стан пов'язаних служб; розбіжність \
     годинника; оновлення шлюзу — чи увімкнені, чи встановлюються лише за кнопкою, з якого каналу \
     і хто його вибрав, що показала остання перевірка, який випуск чекає на встановлення і \
     відколи, яку версію встановлювали востаннє, коли і чим це скінчилося; \
     факт і час вашого «Повідомити про проблему».";
pub const LEVEL1_NEVER: &str = "На рівні 1 НЕ надсилається: вміст чеків (товари, ціни, суми, \
     оплати), XML документів, ім'я та податковий номер касира, ім'я комп'ютера, тексти з журналів \
     шлюзу.";
pub const LEVEL2_SENDS: &str = "Розширена діагностика (лише разом зі статистикою): чеки та інші \
     документи з проблемою — повністю: товари, ціни, суми, оплати, ім'я та податковий номер \
     касира, XML без підпису, історія станів, відповіді податкової; разом із ними — попередній \
     документ каси, теж повністю, навіть якщо він без проблем. Також тексти аварій і помилок \
     журналу роботи, тексти помилок пов'язаних служб, ім'я комп'ютера, текст вашого «Повідомити \
     про проблему». Решта чеків не надсилається.";
pub const NEVER_SENT: &str = "НІКОЛИ, на жодному рівні: особисті ключі, паролі ключів, файли \
     ключів, PIN адмінки (і його хеш), ключ каналу керування, секрет встановлення (він лише \
     підписує запит), облікові дані з налаштувань.";

/// The section of the "Шлюз" page.
pub(super) async fn section(st: &AdminUiState, csrf: &str) -> String {
    let Some(t) = st.inner.telemetry.as_ref() else {
        return String::new();
    };
    let level = consent::level(&st.inner.main).await.unwrap_or(0);
    let mut body = String::from("<h2>Надсилання розробнику</h2><div class=\"card\">");
    if t.cfg.url().is_none() {
        body.push_str(
            "<p>Увімкнути не можна: у налаштуваннях шлюзу (prro.toml) не вказано адресу збору \
             <span class=\"mono\">[telemetry] url</span>. Без неї нічого не надсилається.</p>",
        );
    }
    let disabled = if t.cfg.url().is_none() {
        " disabled"
    } else {
        ""
    };
    let checked = |on: bool| if on { " checked" } else { "" };
    body.push_str(&format!(
        "<form method=\"post\" action=\"/shliuz/telemetriia\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <p><label><input type=\"checkbox\" name=\"level1\" value=\"1\"{c1}{disabled}> \
         Дозволити надсилати розробнику статистику та відомості про помилки</label></p>\
         <p><label><input type=\"checkbox\" name=\"level2\" value=\"1\"{c2}{disabled}> \
         Розширена діагностика: документи з проблемою повністю (лише разом із першим)</label></p>\
         <p><button type=\"submit\"{disabled}>Зберегти</button> \
         <a href=\"/shliuz/shcho-nadsylaietsia\">Що надсилається</a></p></form>\
         <p class=\"small\">Зараз: {now}.</p>{standing}</div>",
        csrf = esc(csrf),
        c1 = checked(level >= 1),
        c2 = checked(level >= 2),
        now = esc(consent::level_words(level)),
        standing = standing_html(st, t, level).await,
    ));
    body
}

/// Waiting for the collector's admission, or refused by it — with the id to name to the
/// support service. Nothing when admitted or when sending is off.
async fn standing_html(
    st: &AdminUiState,
    t: &crate::telemetry::TelemetryHandle,
    level: u8,
) -> String {
    use crate::telemetry::admission;
    if level == 0 {
        return String::new();
    }
    let key = t.cfg.enrollment_key.as_deref();
    let words = admission::standing(&st.inner.main, key)
        .await
        .ok()
        .and_then(admission::words);
    let (Some(words), Ok((id, _))) = (
        words,
        crate::telemetry::install_identity(&st.inner.main).await,
    ) else {
        return String::new();
    };
    format!(
        "<p id=\"telemetry-standing\"><b>{}</b></p><p>Ідентифікатор встановлення: \
         <span class=\"mono\">{}</span></p>",
        esc(words),
        esc(&id)
    )
}

/// `POST /shliuz/telemetriia`.
pub(super) async fn post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let Some(t) = st.inner.telemetry.clone() else {
        return super::pages::not_found().await;
    };
    let l1 = form.get("level1").is_some_and(|v| v == "1");
    let l2 = form.get("level2").is_some_and(|v| v == "1");
    let level = match (l1, l2) {
        (true, true) => 2,
        (true, false) => 1,
        (false, false) => 0,
        (false, true) => {
            let body = "<div class=\"card\"><h1>Не збережено</h1><p>Розширену діагностику можна \
                        увімкнути лише разом зі статистикою та помилками.</p>\
                        <p><a href=\"/shliuz\">Назад</a></p></div>";
            return signed_in_page_in(&st, &sess, Section::Gateway, "Не збережено", false, body)
                .await;
        }
    };
    match consent::set_level(
        &st.inner.main,
        level,
        t.cfg.url().is_some(),
        &t.queue_dir,
        super::AUDIT_ACTOR,
    )
    .await
    {
        Ok(_) => {
            if level > 0 {
                t.wake.notify_one();
            }
            Redirect::to("/shliuz").into_response()
        }
        Err(e) => {
            let body = format!(
                "<div class=\"card\"><h1>Не збережено</h1><p>{}</p><p><a href=\"/shliuz\">Назад</a></p></div>",
                esc(&e.to_string())
            );
            signed_in_page_in(&st, &sess, Section::Gateway, "Не збережено", false, &body).await
        }
    }
}

/// `GET /shliuz/shcho-nadsylaietsia`.
pub(super) async fn what_is_sent(State(st): State<AdminUiState>, headers: HeaderMap) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let Some(t) = st.inner.telemetry.as_ref() else {
        return super::pages::not_found().await;
    };
    let level = consent::level(&st.inner.main).await.unwrap_or(0);
    let id = match crate::telemetry::install_identity(&st.inner.main).await {
        Ok((id, _)) => id,
        Err(e) => return internal_error("telemetry", &e),
    };
    let last = crate::telemetry::queue::last_sent(&t.queue_dir);
    let last_html = match last {
        Some(bytes) => format!(
            "<pre class=\"mono\" id=\"last-sent\">{}</pre>",
            esc(&String::from_utf8_lossy(&bytes))
        ),
        None => "<p>Ще нічого не надсилалось.</p>".to_string(),
    };
    let body = format!(
        "<h1>Що надсилається</h1><div class=\"card\"><p>Зараз: <b>{now}</b>.</p>\
         <p>Ідентифікатор встановлення (назвіть його підтримці): \
         <span class=\"mono\" id=\"install-id\">{id}</span></p>\
         <p>Адреса збору: <span class=\"mono\">{url}</span></p></div>\
         <h2>Рівень 1</h2><div class=\"card\"><p>{l1}</p><p>{l1n}</p></div>\
         <h2>Рівень 2</h2><div class=\"card\"><p>{l2}</p></div>\
         <h2>Ніколи</h2><div class=\"card\"><p>{never}</p></div>\
         <p class=\"small\">Кожні 5 хвилин надсилається також «пульс» — лише ідентифікатор \
         встановлення, версія, час роботи, кількість кас і скільки з них зупинено.</p>\
         <p class=\"small\">Звичайно звіт надсилається раз на заданий у налаштуваннях інтервал. \
         Розробник може на час попросити надсилати звіти частіше — не частіше ніж раз на 30 секунд \
         і щонайбільше на 24 години за один запит (запит можна повторити). Склад звіту від цього не \
         змінюється. Якщо надсилання вимкнено, звіти не надсилаються.</p>\
         <h2>Останній надісланий звіт — точно як надіслано</h2>\
         <p class=\"small\">Доки встановлення чекає підтвердження, замість звітів надсилається \
         його картка — тоді тут вона.</p>{last_html}",
        now = esc(consent::level_words(level)),
        id = esc(&id),
        url = esc(&t
            .cfg
            .url()
            .map(super::shown_address)
            .unwrap_or_else(|| "не вказано".to_string())),
        l1 = esc(LEVEL1_SENDS),
        l1n = esc(LEVEL1_NEVER),
        l2 = esc(LEVEL2_SENDS),
        never = esc(NEVER_SENT),
    );
    signed_in_page_in(
        &st,
        &sess,
        Section::Gateway,
        "Що надсилається",
        false,
        &body,
    )
    .await
}

/// `POST /problemy/povidomyty` — "Повідомити про проблему": the operator's words, kept here,
/// shown in the journal; sent only at level 2 (level 1: the fact, the time, the register).
pub(super) async fn user_report(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let text: String = form
        .get("text")
        .map(|s| s.trim().chars().take(4000).collect())
        .unwrap_or_default();
    if text.is_empty() {
        return Redirect::to("/problemy").into_response();
    }
    let register = form
        .get("kasa")
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() == 10 && s.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or_default();
    let now = crate::problems::store::ts(st.inner.clock.now_utc());
    let saved = sqlx::query("INSERT INTO user_reports (fiscal_number, text) VALUES (?, ?)")
        .bind(&register)
        .bind(&text)
        .execute(&st.inner.main)
        .await;
    if let Err(e) = saved {
        return internal_error("user_reports", &e);
    }
    let occ = crate::problems::store::Occurrence {
        source: crate::problems::Source::User,
        kind: crate::problems::KIND_USER_REPORT.to_string(),
        code: String::new(),
        fiscal_number: register,
        count: 1,
        first_seen_at: now.clone(),
        last_seen_at: now,
        document_id: None,
    };
    if let Err(e) =
        crate::problems::store::record(&st.inner.main, &occ, &crate::problems::gateway_version())
            .await
    {
        return internal_error("problems", &e);
    }
    Redirect::to("/problemy").into_response()
}
