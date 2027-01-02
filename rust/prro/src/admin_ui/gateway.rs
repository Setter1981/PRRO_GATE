//! "Шлюз" — the gateway's own settings as `prro.toml` gives them, to look at: listeners and
//! the registers they serve, the tax-service address of each register, offline automation,
//! the admin page's address, the keys folder, backups. Nothing here is changed from the
//! page: the file is read at start, so a change to it takes effect after a restart.
//!
//! No secret is on this page: the config holds none (key passwords live in the secure
//! database, the admin PIN as a salted hash), an address is shown without any
//! `user:password@` part, and the keys folder is named, never listed.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;

use super::glossary::Tone;
use super::html::{esc, Section};
use super::pages::{badge, internal_error, session, signed_in_page_in, to_login};
use super::AdminUiState;
// An address as shown: without a `user:password@` part, should one ever be written there.
use crate::config::shown_address;
use crate::config::ListenerKind;
use crate::db::models::enums::FiscalMode;
use crate::db::repositories::fiscal_number_config;
use crate::runtime::environment_guard;
use crate::update::auto_install::{self, AutoInstall};
use crate::update::controller::Withheld;

/// Only the scheme and the host of an address — `https://cabinet.tax.gov.ua:9443`: no
/// `user:password@` part, no path, no query.
pub fn host_only(url: &str) -> String {
    let shown = shown_address(url);
    let (scheme, rest) = match shown.split_once("://") {
        Some((s, r)) => (format!("{s}://"), r),
        None => (String::new(), shown.as_str()),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    format!("{scheme}{}", &rest[..end])
}

/// Where a register of `mode` sends its documents by the service's config (the "Шлюз" page's
/// rule): the address, or — in words — why there is none.
pub(super) fn register_address(
    endpoint: Option<&str>,
    test_endpoint: Option<&str>,
    fiscal_number: &str,
    mode: FiscalMode,
) -> Result<String, &'static str> {
    let endpoint = endpoint.unwrap_or("").trim().to_string();
    if endpoint.is_empty() {
        return Err("адресу ДПС не вказано");
    }
    environment_guard::route(
        [(fiscal_number.to_string(), mode)],
        &endpoint,
        test_endpoint,
    )
    .map(|routing| {
        routing
            .test_route
            .map(|(addr, _)| addr)
            .unwrap_or_else(|| endpoint.clone())
    })
    .map_err(|e| route_refusal(&e))
}

pub(super) fn route_refusal(e: &environment_guard::EnvironmentError) -> &'static str {
    use environment_guard::EnvironmentError as E;
    match e {
        E::UnreadableEndpoint { .. } => "адресу ДПС не вдається прочитати",
        E::TestRegisterOnOtherEndpoint { .. } => {
            "тестова каса, а адреса не тестова — служба з такими налаштуваннями не запуститься"
        }
        E::ProductionRegisterOnTestEndpoint { .. } => {
            "фіскальна каса, а адреса тестова — служба з такими налаштуваннями не запуститься"
        }
        E::TestEndpointNotTest { .. } => {
            "адреса для тестових кас не тестова — служба з такими налаштуваннями не запуститься"
        }
    }
}

fn yes_no(b: bool) -> String {
    if b {
        badge("так", Tone::Ok)
    } else {
        badge("ні", Tone::Neutral)
    }
}

/// An offline time limit: "так" when enforced; when config lifts it, by what and why — in words.
pub(super) fn offline_limit(lifted_by: Option<&str>) -> String {
    use crate::services::offline_regime::{LIFTED_WHY_UA, REGIME_KEY};
    let Some(key) = lifted_by else {
        return yes_no(true);
    };
    let word = if key == REGIME_KEY {
        "ні — знято на період воєнного / надзвичайного стану".to_string()
    } else {
        format!(
            "ні — знято налаштуванням {} = false",
            key.trim_start_matches("offline.")
        )
    };
    format!(
        "{}<div class=\"small\">{}</div>",
        badge(&word, Tone::Warn),
        esc(LIFTED_WHY_UA)
    )
}

fn row(label: &str, value_html: &str) -> String {
    format!("<dt>{}</dt><dd>{value_html}</dd>", esc(label))
}

/// `GET /shliuz`.
pub(super) async fn page(State(st): State<AdminUiState>, headers: HeaderMap) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let Some(s) = st.inner.settings.as_ref() else {
        let body = format!(
            "<div class=\"card\"><h1>Шлюз</h1><p>Налаштування шлюзу цій адмінці \
             недоступні.</p></div>{}",
            super::telemetry::section(&st, &sess.csrf).await
        );
        return signed_in_page_in(&st, &sess, Section::Gateway, "Шлюз", false, &body).await;
    };
    let cfg = &s.config;
    let registers = match fiscal_number_config::list_all(&st.inner.main).await {
        Ok(r) => r,
        Err(e) => return internal_error("fiscal_number_config", &e),
    };
    let mut body = String::from(
        "<h1>Шлюз</h1><p class=\"small\">Налаштування з файлу prro.toml — лише для перегляду. \
         Служба читає файл під час запуску: зміна у файлі набуде чинності після перезапуску \
         служби.</p>",
    );
    body.push_str(&super::telemetry::section(&st, &sess.csrf).await);

    // Listeners.
    body.push_str("<h2>Слухачі</h2>");
    let set = match crate::runtime::page_listeners::load(cfg, &st.inner.main).await {
        Ok(set) => set,
        Err(e) => return internal_error("register_listeners", &e),
    };
    if set.listeners.is_empty() {
        body.push_str(
            "<div class=\"card\"><p>Слухачів немає: касові програми не мають куди \
             надсилати запити.</p></div>",
        );
    } else {
        body.push_str(
            "<div class=\"table-wrap\"><table><thead><tr><th>Адреса</th><th>Тип</th>\
             <th>Програма (driver_id)</th><th>Каса</th><th>Де задано</th></tr></thead><tbody>",
        );
        for one in &set.listeners {
            let l = &one.cfg;
            let made = if one.page_made {
                "в адмінці, налаштування каси"
            } else {
                "prro.toml"
            };
            let kind = match l.kind {
                ListenerKind::RestHttp if one.tls => badge("REST (HTTPS)", Tone::Info),
                ListenerKind::RestHttp => badge("REST (HTTP)", Tone::Info),
                ListenerKind::Maria304Tcp => {
                    badge("maria304 — служба його не запускає", Tone::Warn)
                }
                ListenerKind::WebcheckXmlrpc => {
                    badge("WebCheck XML-RPC — служба його не запускає", Tone::Warn)
                }
            };
            let known = registers.iter().any(|r| r.fiscal_number == l.fiscal_number);
            body.push_str(&format!(
                "<tr><td class=\"mono\">{}:{}</td><td>{kind}</td><td>{}</td><td>{} {}</td>\
                 <td>{made}</td></tr>",
                esc(&l.listen_addr),
                l.port,
                esc(&l.driver_id),
                esc(&l.fiscal_number),
                if known {
                    String::new()
                } else {
                    badge("каси ще немає в шлюзі", Tone::Warn)
                }
            ));
        }
        body.push_str("</tbody></table></div>");
    }

    // The tax service.
    let dps = &cfg.supervisor.dps;
    let endpoint = dps.endpoint.as_deref().unwrap_or("").trim().to_string();
    body.push_str("<h2>Податкова служба (ДПС)</h2><div class=\"card\"><dl>");
    body.push_str(&row(
        "Основна адреса",
        &if endpoint.is_empty() {
            badge("не вказано", Tone::Warn)
        } else {
            format!(
                "<span class=\"mono\">{}</span>",
                esc(&shown_address(&endpoint))
            )
        },
    ));
    body.push_str(&row(
        "Адреса для тестових кас",
        &match dps
            .test_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            Some(t) => format!("<span class=\"mono\">{}</span>", esc(&shown_address(t))),
            None => "не вказано окремо".to_string(),
        },
    ));
    body.push_str(&row(
        "Час очікування відповіді",
        &format!("{} с", dps.request_timeout_seconds),
    ));
    body.push_str("</dl></div>");
    if !registers.is_empty() {
        body.push_str(
            "<div class=\"table-wrap\"><table><thead><tr><th>Каса</th><th>Режим</th>\
             <th>Куди надсилає документи</th></tr></thead><tbody>",
        );
        for r in &registers {
            let mode = match r.fiscal_mode {
                FiscalMode::Test => badge("тестова", Tone::Info),
                FiscalMode::Prod => badge("фіскальна", Tone::Neutral),
            };
            let address = if endpoint.is_empty() {
                badge("адресу ДПС не вказано", Tone::Warn)
            } else {
                match environment_guard::route(
                    [(r.fiscal_number.clone(), r.fiscal_mode)],
                    &endpoint,
                    dps.test_endpoint.as_deref(),
                ) {
                    Ok(routing) => {
                        let to = routing
                            .test_route
                            .map(|(addr, _)| addr)
                            .unwrap_or_else(|| endpoint.clone());
                        format!("<span class=\"mono\">{}</span>", esc(&shown_address(&to)))
                    }
                    // In words of our own: the error's sentence carries the address as written.
                    Err(e) => badge(route_refusal(&e), Tone::Bad),
                }
            };
            body.push_str(&format!(
                "<tr><td class=\"mono\">{}</td><td>{mode}</td><td>{address}</td></tr>",
                esc(&r.fiscal_number)
            ));
        }
        body.push_str("</tbody></table></div>");
    }

    // Offline automation.
    let o = &cfg.offline;
    body.push_str("<h2>Офлайн</h2><div class=\"card\"><dl>");
    body.push_str(&row(
        "Сам переходити в офлайн, коли ДПС недоступна",
        &yes_no(o.auto_enter_on_unreachable),
    ));
    body.push_str(&row(
        "Спроб з'єднання до переходу",
        &o.auto_enter_probe_attempts.to_string(),
    ));
    body.push_str(&row(
        "Одна спроба, мс",
        &o.auto_enter_probe_timeout_ms.to_string(),
    ));
    body.push_str(&row(
        "Сам переходити в офлайн, коли ДПС каже, що касу не зареєстровано",
        &yes_no(o.auto_enter_on_not_registered),
    ));
    body.push_str(&row(
        "Перевірка повернення в онлайн, с",
        &o.return_online_probe_interval_seconds.to_string(),
    ));
    body.push_str(&row(
        "Сам просити офлайн-коди",
        &yes_no(o.auto_replenish_codes),
    ));
    body.push_str(&row(
        "Просити, коли вільних кодів не більше",
        &o.auto_replenish_min_free.to_string(),
    ));
    body.push_str(&row(
        "Скільки кодів просити",
        &o.auto_replenish_batch.to_string(),
    ));
    body.push_str(&row(
        "Перевіряти кожні, с",
        &o.auto_replenish_check_interval_seconds.to_string(),
    ));
    body.push_str(&row(
        "Пауза після відмови ДПС, с",
        &o.auto_replenish_backoff_seconds.to_string(),
    ));
    body.push_str(&row("Ліміт зміни 24 год", &yes_no(o.enforce_shift_24h)));
    body.push_str(&row(
        "Воєнний / надзвичайний стан (ліміти офлайну 36 і 168 год знято)",
        &yes_no(o.emergency_regime),
    ));
    body.push_str(&row(
        "Ліміт офлайн-сесії 36 год",
        &offline_limit(o.session_36h_lifted_by()),
    ));
    body.push_str(&row(
        "Ліміт офлайну 168 год на місяць",
        &offline_limit(o.month_168h_lifted_by()),
    ));
    body.push_str(
        "</dl><p class=\"small\">Власні числа каси (мінімум і скільки просити) — у \
                   налаштуваннях каси; там, де вони 0, діють числа шлюзу.</p></div>",
    );

    // The admin page and its keys folder.
    body.push_str("<h2>Адмінка</h2><div class=\"card\"><dl>");
    body.push_str(&row(
        "Адреса",
        &format!("<span class=\"mono\">{}</span>", esc(&cfg.admin_ui.listen)),
    ));
    body.push_str(&row(
        "Тека для завантажених ключів",
        &format!(
            "<span class=\"mono\">{}</span>{}",
            esc(&s.keys_dir.display().to_string()),
            if cfg.admin_ui.keys_dir.is_none() {
                "<div class=\"small\">поруч із захищеною базою (admin_ui.keys_dir не вказано)</div>"
            } else {
                ""
            }
        ),
    ));
    body.push_str("</dl></div>");

    // Databases and backups.
    let b = &cfg.backup;
    body.push_str("<h2>Бази даних і резервні копії</h2><div class=\"card\"><dl>");
    body.push_str(&row(
        "Основна база",
        &format!(
            "<span class=\"mono\">{}</span>",
            esc(&cfg.database.db_path.display().to_string())
        ),
    ));
    body.push_str(&row(
        "Захищена база",
        &format!(
            "<span class=\"mono\">{}</span>",
            esc(&cfg.database.secure_db_path.display().to_string())
        ),
    ));
    body.push_str(&row("Резервні копії", &yes_no(b.enabled)));
    body.push_str(&row(
        "Тека копій",
        &format!(
            "<span class=\"mono\">{}</span>",
            esc(&b.dir.display().to_string())
        ),
    ));
    body.push_str(&row(
        "Як часто",
        &format!("кожні {} с", b.clamped_interval_seconds().0),
    ));
    body.push_str(&row("Зберігати останніх", &b.keep_last.to_string()));
    body.push_str(&row("Не старші за, днів", &b.max_age_days.to_string()));
    body.push_str(&row(
        "Звіряти касу з ДПС після відновлення",
        &yes_no(b.tip_guard_enabled),
    ));
    body.push_str("</dl></div>");

    if let Some(updates) = st.updates() {
        let status = updates.status_with_switch(&st.inner.main).await;
        body.push_str(&update_block(&status, &sess.csrf, None));
        body.push_str(&channel_block(&st, updates, &sess.csrf, None).await);
    }

    signed_in_page_in(&st, &sess, Section::Gateway, "Шлюз", false, &body).await
}

/// The automatic-install switch's row: which mode is on (`update::auto_install`).
fn auto_install_value(mode: Option<AutoInstall>) -> String {
    match mode {
        Some(AutoInstall::Automatic) => badge("так — коли правила дозволяють", Tone::Ok),
        Some(AutoInstall::OnRequest) => badge("ні — лише за командою оператора", Tone::Warn),
        None => "—".to_string(),
    }
}

/// The self-update block: running version, staged version, state, last result, the button
/// "install now" — the same action as `prro admin update install` — and the switch "only by
/// the button" — the same as `prro admin update auto on|off`.
fn update_block(
    s: &crate::update::controller::Status,
    csrf: &str,
    answer: Option<(Tone, &str)>,
) -> String {
    let dash = |v: &Option<String>| esc(v.as_deref().unwrap_or("—"));
    let mut b = String::from("<h2 id=\"onovlennia\">Оновлення програми</h2><div class=\"card\">");
    if let Some((tone, text)) = answer {
        b.push_str(&format!("<p>{}</p>", badge(text, tone)));
    }
    b.push_str("<dl>");
    b.push_str(&row(
        "Працює версія",
        &format!("<span class=\"mono\">{}</span>", esc(&s.running_version)),
    ));
    b.push_str(&row("Оновлення увімкнені", &yes_no(s.enabled)));
    b.push_str(&row("Ключ випуску вбудовано", &yes_no(s.trusted_keys)));
    b.push_str(&row(
        "Завантажена версія",
        &match (&s.staged_version, &s.staged_urgency) {
            (Some(v), Some(u)) => format!("<span class=\"mono\">{}</span> ({})", esc(v), esc(u)),
            _ => "—".to_string(),
        },
    ));
    b.push_str(&row("Стан останнього оновлення", &dash(&s.state)));
    b.push_str(&row("Чим завершилось", &dash(&s.state_result)));
    if let Some(failed) = &s.failed_package {
        b.push_str(&row("Сам не встановлюється знову", &esc(failed)));
    }
    b.push_str(&row("Остання перевірка", &dash(&s.last_check)));
    b.push_str(&row("Результат перевірки", &dash(&s.last_result)));
    // The staged release waiting for its moment (what `GET /v1/status/:fn` shows as
    // `pending_restart`): the version, since when, and what it waits for.
    if let Some((version, since, waits_for)) = &s.waiting {
        let why = match waits_for.as_str() {
            crate::update::controller::WAITS_FOR_SHIFT => {
                "відкрита зміна — звичайне оновлення встановлюється, коли всі зміни закриті"
            }
            crate::update::controller::WAITS_FOR_DOCUMENT => "документ у дорозі",
            _ => "команда оператора",
        };
        b.push_str(&row(
            WAITING_ROW,
            &format!(
                "<span class=\"mono\">{}</span> з <span class=\"mono\">{}</span> — {why}",
                esc(version),
                esc(since)
            ),
        ));
    }
    // Design §12.2: what the release's second signature showed — required to install.
    b.push_str(&row(SECOND_SIGNATURE_ROW, &dash(&s.second_signature)));
    // "Only by the button" (`update::auto_install`): after the rows above, which stay as they
    // were.
    b.push_str(&row(
        "Встановлювати оновлення самостійно",
        &auto_install_value(s.auto_install),
    ));
    if let Some(waiting) = s.waiting_for_operator() {
        b.push_str(&row(
            "Чекає на оператора",
            &format!(
                "<span class=\"mono\">{}</span> — шлюз сам її не встановить; «Встановити зараз» \
                 встановлює за тими самими правилами",
                esc(&waiting)
            ),
        ));
    }
    b.push_str("</dl>");
    if s.failed_package.is_some() {
        b.push_str(&format!(
            "<form method=\"post\" action=\"/shliuz/onovlennia/povtor\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
             <button type=\"submit\">Спробувати ще раз</button></form>\
             <p class=\"small\">Цей пакет не пройшов перевірку перед встановленням або був \
             відкочений після запуску, тож шлюз сам його більше не бере. Кнопка завантажує його \
             ще раз — для однієї спроби; встановлюється він за тими самими правилами. Випуск з \
             іншим пакетом береться як завжди.</p>",
            esc(csrf)
        ));
    }
    if s.staged_version.is_some() {
        b.push_str(&format!(
            "<form method=\"post\" action=\"/shliuz/onovlennia\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
             <button type=\"submit\">Встановити зараз</button></form>\
             <p class=\"small\">Лише якщо правила дозволяють: жоден документ не в дорозі; \
             звичайне оновлення — лише коли всі зміни закриті.</p>",
            esc(csrf)
        ));
    }
    let (to, button) = match s.auto_install {
        Some(AutoInstall::OnRequest) => ("on", "Дозволити шлюзу встановлювати самостійно"),
        _ => ("off", "Встановлювати лише за командою оператора"),
    };
    b.push_str(&format!(
        "<form method=\"post\" action=\"{AUTO_INSTALL_PATH}\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <input type=\"hidden\" name=\"auto\" value=\"{to}\">\
         <button type=\"submit\">{button}</button></form>\
         <p class=\"small\">Заборона стосується лише самостійного встановлення: шлюз і далі сам \
         перевіряє та завантажує оновлення і показує, що чекає. «Встановити зараз» (і команда \
         <span class=\"mono\">prro admin update install</span>) встановлює за тими самими \
         правилами, що й завжди.</p>",
        esc(csrf)
    ));
    b.push_str("</div>");
    b
}

/// Where the update channel's form posts.
pub const CHANNEL_PATH: &str = "/shliuz/onovlennia/kanal";

/// The update channel's block, beside the self-update's: which one is in force, who chose it, and
/// the switch — the same as `prro admin update channel <name>` (`update::channel`).
async fn channel_block(
    st: &AdminUiState,
    updates: &crate::update::controller::UpdateController,
    csrf: &str,
    answer: Option<(Tone, &str)>,
) -> String {
    let mut b = String::from("<h2 id=\"kanal\">Канал оновлень</h2><div class=\"card\">");
    if let Some((tone, text)) = answer {
        b.push_str(&format!("<p>{}</p>", badge(text, tone)));
    }
    let now = match updates.channel(&st.inner.main).await {
        Ok(now) => now,
        Err(e) => {
            b.push_str(&format!(
                "<p>Не прочитано: {}</p></div>",
                esc(&e.to_string())
            ));
            return b;
        }
    };
    let Some(name) = now.name else {
        b.push_str(
            "<p>Адреса в <span class=\"mono\">[updates] manifest_url</span> каналу не називає: \
             перемикати нічого.</p></div>",
        );
        return b;
    };
    let chosen = match &now.set {
        Some((via, at)) => format!("{}, {}", channel_chosen_by(via), esc(at)),
        None => "у файлі налаштувань".to_string(),
    };
    b.push_str("<dl>");
    b.push_str(&row(
        "Канал",
        &format!("<span class=\"mono\">{}</span>", esc(&name)),
    ));
    b.push_str(&row("Вибрано", &chosen));
    b.push_str("</dl>");
    b.push_str(&format!(
        "<form method=\"post\" action=\"{CHANNEL_PATH}\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <input name=\"channel\" maxlength=\"32\" required> \
         <button type=\"submit\">Перейти на канал</button></form>\
         <p class=\"small\">Спершу шлюз перевіряє, що на новому каналі є підписаний випуск, — \
         інакше нічого не змінюється. Завантажене зі старого каналу забувається. На старішу \
         версію перехід не повертає. Чи вмикати оновлення і хто їх встановлює, канал не змінює. \
         Канал може змінити й розробник; заборонити — \
         <span class=\"mono\">[updates] collector_channels = []</span>.</p></div>",
        esc(csrf)
    ));
    b
}

/// Who chose the channel, in words.
fn channel_chosen_by(via: &str) -> &'static str {
    match via {
        crate::update::channel::VIA_COLLECTOR => "розробник (збирач звітів)",
        super::AUDIT_ACTOR => "на цій сторінці",
        auto_install::VIA_CLI => "командою prro admin",
        _ => "—",
    }
}

/// `POST /shliuz/onovlennia/kanal` — take the updates from another channel: the same
/// [`crate::update::controller::UpdateController::set_channel`] as the command line's.
pub(super) async fn set_channel(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    axum::extract::Form(form): axum::extract::Form<std::collections::HashMap<String, String>>,
) -> Response {
    use crate::update::channel::{Refused, Set};
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let Some(updates) = st.updates().cloned() else {
        return super::pages::not_found().await;
    };
    let name = form.get("channel").map_or("", |c| c.trim());
    let (tone, text) = match updates.set_channel(name, super::AUDIT_ACTOR).await {
        Ok(Set::Changed { to, offers, .. }) => {
            (Tone::Ok, format!("Збережено: канал {to}. {offers}"))
        }
        Ok(Set::Unchanged(_)) => (Tone::Info, "Без змін: цей канал уже вибрано.".to_string()),
        Err(refused) => {
            let why = match &refused {
                Refused::BadName => {
                    "назва каналу — від 1 до 32 символів a-z, 0-9 і «-», не з «-» на початку".into()
                }
                Refused::NotProven(why) => format!("на каналі немає перевіреного випуску ({why})"),
                Refused::Busy => "саме триває перевірка або встановлення; спробуйте ще раз".into(),
                other => other.line(),
            };
            (Tone::Bad, format!("Канал не змінено: {why}."))
        }
    };
    let status = updates.status_with_switch(&st.inner.main).await;
    let body = format!(
        "<h1>Шлюз</h1>{}{}",
        update_block(&status, &sess.csrf, None),
        channel_block(&st, &updates, &sess.csrf, Some((tone, &text))).await
    );
    signed_in_page_in(&st, &sess, Section::Gateway, "Шлюз", false, &body).await
}

/// Where the switch "only by the button" posts.
pub const AUTO_INSTALL_PATH: &str = "/shliuz/onovlennia/avto";

/// The block's row of the second signature (design §12.2): required, not a report.
pub const SECOND_SIGNATURE_ROW: &str = "Другий підпис випуску (потрібен для встановлення)";

/// The block's row of a staged release waiting for its moment.
pub const WAITING_ROW: &str = "Чекає на момент встановлення";

/// What «Встановити зараз» answers when the release's second signature is not enough
/// (`update::controller::Withheld::SecondSignature`).
pub fn second_signature_refusal(version: &crate::update::Version, why: &str) -> String {
    format!(
        "Не встановлено: випуск {version} чекає на другий підпис ({why}). Шлюз встановлює випуск \
         лише тоді, коли його маніфест підписали {} різні ключі випуску. Нічого не змінено.",
        prro_release_trust::RELEASE_ROOT_THRESHOLD
    )
}

/// `POST /shliuz/onovlennia/avto` — the switch "only by the button": the same
/// [`crate::update::auto_install::set`] as `prro admin update auto on|off` (audited with the
/// admin page's actor; the position already in force changes nothing and says so).
pub(super) async fn set_auto_install(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    axum::extract::Form(form): axum::extract::Form<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let Some(updates) = st.updates().cloned() else {
        return super::pages::not_found().await;
    };
    let to = match form.get("auto").map(String::as_str) {
        Some("on") => Some(AutoInstall::Automatic),
        Some("off") => Some(AutoInstall::OnRequest),
        _ => None,
    };
    let answer = match to {
        None => (
            Tone::Warn,
            "Не збережено: форма не вказала, що обрати. Оновіть сторінку.".to_string(),
        ),
        Some(to) => match auto_install::set(&st.inner.main, to, super::AUDIT_ACTOR).await {
            Ok(auto_install::Set::Changed {
                to: AutoInstall::Automatic,
                ..
            }) => (
                Tone::Ok,
                "Збережено: шлюз сам встановлює оновлення, коли правила дозволяють.".to_string(),
            ),
            Ok(auto_install::Set::Changed { .. }) => (
                Tone::Ok,
                "Збережено: оновлення встановлюються лише за командою оператора. Шлюз і \
                     далі сам перевіряє та завантажує їх."
                    .to_string(),
            ),
            Ok(auto_install::Set::Unchanged(_)) => (
                Tone::Info,
                "Без змін: перемикач уже в цьому положенні.".to_string(),
            ),
            Err(e) => (Tone::Bad, format!("Не збережено: збій бази даних: {e}")),
        },
    };
    let status = updates.status_with_switch(&st.inner.main).await;
    let body = format!(
        "<h1>Шлюз</h1>{}",
        update_block(&status, &sess.csrf, Some((answer.0, &answer.1)))
    );
    signed_in_page_in(&st, &sess, Section::Gateway, "Шлюз", false, &body).await
}

/// `POST /shliuz/onovlennia` — "install now", through the service's update controller (the
/// same `install_by_operator` the command line runs: the same second signature and the same
/// rules, no override).
pub(super) async fn install_update(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    axum::extract::Form(form): axum::extract::Form<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let Some(updates) = st.updates().cloned() else {
        return super::pages::not_found().await;
    };
    let answer = updates.install_by_operator(super::AUDIT_ACTOR).await;
    let (tone, text) = match &answer {
        Ok(line) => (Tone::Ok, line.clone()),
        Err(Withheld::SecondSignature { version, why }) => {
            (Tone::Bad, second_signature_refusal(version, why))
        }
        Err(withheld) => (Tone::Warn, withheld.line()),
    };
    crate::update::audit(
        &st.inner.main,
        crate::operator_actions::OPERATOR_ACTION_EVENT,
        crate::db::models::enums::Severity::Info,
        &serde_json::json!({
            "command": "update install", "via": "admin_ui",
            "actor": super::AUDIT_ACTOR, "ok": answer.is_ok(),
        }),
    )
    .await;
    let status = updates.status_with_switch(&st.inner.main).await;
    let body = format!(
        "<h1>Шлюз</h1>{}",
        update_block(&status, &sess.csrf, Some((tone, &text)))
    );
    signed_in_page_in(&st, &sess, Section::Gateway, "Шлюз", false, &body).await
}

/// `POST /shliuz/onovlennia/povtor` — "try once more": the check that takes once more a
/// release whose package failed its pre-flight or was rolled back — the same
/// `check --retry-failed` the command line runs (one attempt; the install that follows goes by
/// the same rules).
pub(super) async fn retry_failed_update(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    axum::extract::Form(form): axum::extract::Form<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let Some(updates) = st.updates().cloned() else {
        return super::pages::not_found().await;
    };
    let answer = updates.check_retrying_failed().await;
    let (tone, text) = match &answer {
        Ok(line) => (Tone::Ok, line.as_str()),
        Err(line) => (Tone::Warn, line.as_str()),
    };
    crate::update::audit(
        &st.inner.main,
        crate::operator_actions::OPERATOR_ACTION_EVENT,
        crate::db::models::enums::Severity::Info,
        &serde_json::json!({
            "command": "update check --retry-failed", "via": "admin_ui",
            "actor": super::AUDIT_ACTOR, "ok": answer.is_ok(),
        }),
    )
    .await;
    let status = updates.status_with_switch(&st.inner.main).await;
    let body = format!(
        "<h1>Шлюз</h1>{}",
        update_block(&status, &sess.csrf, Some((tone, text)))
    );
    signed_in_page_in(&st, &sess, Section::Gateway, "Шлюз", false, &body).await
}

#[cfg(test)]
mod tests {
    use super::shown_address;

    #[test]
    fn addresses_lose_any_credentials() {
        assert_eq!(
            shown_address("https://user:secret@dps.example:9443/x"),
            "https://dps.example:9443/x"
        );
        assert_eq!(
            shown_address("https://cabinet.tax.gov.ua:9443"),
            "https://cabinet.tax.gov.ua:9443"
        );
        assert_eq!(shown_address("host:1/a@b"), "host:1/a@b");
    }

    /// The address a register talks to, by the "Шлюз" page's rule — and, in words, why there
    /// is none.
    #[test]
    fn register_address_decides_the_address_or_says_why_not() {
        use super::register_address;
        use crate::db::models::enums::FiscalMode;
        const MAIN: &str = "https://fiscal.example.ua:443";
        const DEMO: &str = "https://cabinet.tax.gov.ua:9443";
        const LOCAL: &str = "http://127.0.0.1:18999";
        let fnum = "4000000001";
        // A fiscal register: the main address.
        assert_eq!(
            register_address(Some(MAIN), None, fnum, FiscalMode::Prod),
            Ok(MAIN.to_string())
        );
        // A test register beside it: the demo server, or the configured test address.
        assert_eq!(
            register_address(Some(MAIN), None, fnum, FiscalMode::Test),
            Ok(DEMO.to_string())
        );
        assert_eq!(
            register_address(Some(MAIN), Some(LOCAL), fnum, FiscalMode::Test),
            Ok(LOCAL.to_string())
        );
        // A test-only gateway: the main (test) address itself.
        assert_eq!(
            register_address(Some(DEMO), None, fnum, FiscalMode::Test),
            Ok(DEMO.to_string())
        );
        // Refusals.
        for missing in [None, Some(""), Some("   ")] {
            assert_eq!(
                register_address(missing, None, fnum, FiscalMode::Prod),
                Err("адресу ДПС не вказано")
            );
        }
        assert_eq!(
            register_address(Some(DEMO), None, fnum, FiscalMode::Prod),
            Err("фіскальна каса, а адреса тестова — служба з такими налаштуваннями не запуститься")
        );
        assert_eq!(
            register_address(Some(MAIN), Some(MAIN), fnum, FiscalMode::Test),
            Err(
                "адреса для тестових кас не тестова — служба з такими налаштуваннями не \
                 запуститься"
            )
        );
        assert_eq!(
            register_address(Some("not an address"), None, fnum, FiscalMode::Prod),
            Err("адресу ДПС не вдається прочитати")
        );
    }

    /// The "Шлюз" page says what a staged release waits for — each of the three reasons in its
    /// own words — with the version and since when; nothing waiting, no such row.
    #[test]
    fn the_update_block_says_what_a_staged_release_waits_for() {
        use super::{update_block, WAITING_ROW};
        use crate::update::controller::{
            Status, WAITS_FOR_DOCUMENT, WAITS_FOR_OPERATOR_REQUEST, WAITS_FOR_SHIFT,
        };
        let status = |waiting: Option<&str>| Status {
            running_version: "0.2.1".to_string(),
            enabled: true,
            trusted_keys: true,
            manifest_url: None,
            staged_version: Some("0.2.2".to_string()),
            staged_urgency: Some("normal".to_string()),
            state: None,
            state_result: None,
            failed_package: None,
            last_check: None,
            last_result: None,
            second_signature: None,
            install_waits: None,
            auto_install: None,
            waiting: waiting.map(|why| {
                (
                    "0.2.2".to_string(),
                    "2026-12-21T10:00:00+00:00".to_string(),
                    why.to_string(),
                )
            }),
        };
        let reasons = [
            (WAITS_FOR_SHIFT, "— відкрита зміна"),
            (WAITS_FOR_DOCUMENT, "— документ у дорозі"),
            (WAITS_FOR_OPERATOR_REQUEST, "— команда оператора"),
        ];
        for (why, words) in reasons {
            let block = update_block(&status(Some(why)), "csrf", None);
            assert!(block.contains(WAITING_ROW), "{why}: {block}");
            assert!(block.contains(words), "{why}: {block}");
            assert!(
                block.contains("2026-12-21T10:00:00+00:00"),
                "{why}: {block}"
            );
            for (other, other_words) in reasons {
                if other != why {
                    assert!(!block.contains(other_words), "{why} shows {other}: {block}");
                }
            }
        }
        let nothing = update_block(&status(None), "csrf", None);
        assert!(!nothing.contains(WAITING_ROW), "{nothing}");
    }

    /// An offline time limit config lifts says so in words — by the regime or by its own key —
    /// with the law's reason and that offline codes stay mandatory; an enforced one says "так".
    #[test]
    fn a_lifted_offline_limit_says_why_in_words() {
        use super::offline_limit;
        let enforced = offline_limit(None);
        assert!(enforced.contains(">так<"), "{enforced}");
        assert!(!enforced.contains("знято"), "{enforced}");
        let regime = offline_limit(Some("offline.emergency_regime"));
        for words in [
            "ні — знято на період воєнного / надзвичайного стану",
            "воєнного, надзвичайного стану або обставин непереборної сили",
            "довше за 36 год підряд і 168 год на місяць",
            "розд. II «Прикінцеві положення», п. 13",
            "Офлайн-коди лишаються обов",
            "Час офлайну й далі рахується",
        ] {
            assert!(regime.contains(words), "{words}: {regime}");
        }
        assert!(regime.contains("badge warn"), "{regime}");
        let own_key = offline_limit(Some("offline.enforce_offline_month_168h"));
        // The page escapes `=` (`html::esc`): it reads "… = false".
        assert!(
            own_key.contains("ні — знято налаштуванням enforce_offline_month_168h &#61; false"),
            "{own_key}"
        );
        assert!(own_key.contains("Офлайн-коди лишаються обов"), "{own_key}");
    }

    #[test]
    fn host_only_drops_credentials_path_and_query() {
        use super::host_only;
        assert_eq!(
            host_only("https://user:secret@dps.example:9443/x?token=1"),
            "https://dps.example:9443"
        );
        assert_eq!(
            host_only("https://cabinet.tax.gov.ua:9443"),
            "https://cabinet.tax.gov.ua:9443"
        );
        assert_eq!(host_only("host:1/a@b"), "host:1");
    }
}
