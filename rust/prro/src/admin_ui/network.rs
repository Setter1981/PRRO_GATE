//! «Доступ з мережі» — the card of a register's settings page about who may call its listener: this
//! computer or the network too, the callers' keys, the web pages, HTTPS with its certificate, and what
//! is left to do in the Windows firewall.
//!
//! Every action calls the function `prro admin set-network`, `caller-key`, `set-caller-key-required`,
//! `set-origins` or `tls` calls, and every refusal is theirs: no rule is added here ([`refusal_text`]
//! only says it in Ukrainian). What the card shows of the listener is what the running service answers
//! with ([`PageListeners::in_force`]), not what the settings ask for.
//!
//! A caller's new key is put on one page, the answer to the form that made it, and nowhere else. The
//! only file a route here serves is the PUBLIC certificate ([`admin_tls::public_cert`]).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::path::Path as FilePath;

use axum::extract::{Form, Path, State};
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use chrono::Utc;

use super::glossary::Tone;
use super::html::{self, esc};
use super::pages::{badge, session, to_login};
use super::settings::{actor, cfg_error_text, change, render};
use super::{AdminSettings, AdminUiState};
use crate::admin_tls;
use crate::admin_w4_z0::{self as cfg, CallerAccess, CfgAdminError, MAX_LABEL_CHARS, MAX_ORIGINS};
use crate::db::repositories::ingress_callers::{CallerKey, CallerSettings};
use crate::runtime::ingress::tls::{self, day, About, Wrong};
use crate::runtime::page_listeners::{url, PageListeners};
use crate::services::deregistered;

// ───────────────────────────── the card ─────────────────────────────

/// How the listener answers: what the running service does, and — on a page with no service behind it —
/// what the settings say.
struct Now {
    at: Option<SocketAddr>,
    https: bool,
}

impl Now {
    fn of(st: &AdminUiState, access: &CallerAccess, fiscal_number: &str) -> Self {
        let Some(service) = service(st) else {
            return Self {
                at: access.answers_at,
                https: access.settings.tls,
            };
        };
        let in_force = service.in_force(fiscal_number);
        Self {
            at: in_force.as_ref().map(|n| n.at),
            https: in_force.is_some_and(|n| n.certificate.is_some()),
        }
    }

    fn on_network(&self) -> bool {
        self.at.is_some_and(|at| !at.ip().is_loopback())
    }

    /// The card's one line while it is closed.
    fn in_short(&self, access: &CallerAccess) -> String {
        if access.answers_at.is_none() {
            return "немає слухача".into();
        }
        let Some(at) = self.at else {
            return "слухач не відповідає".into();
        };
        let whom = if at.ip().is_loopback() {
            "лише цей комп'ютер"
        } else {
            "мережа"
        };
        format!("{whom}, {}", if self.https { "HTTPS" } else { "HTTP" })
    }
}

fn service(st: &AdminUiState) -> Option<&PageListeners> {
    st.inner.page_listeners.as_ref()
}

fn mono(text: impl std::fmt::Display) -> String {
    format!("<span class=\"mono\">{}</span>", esc(&text.to_string()))
}

/// The addresses other computers may call a listener that answers at `at` by.
async fn addresses_for_others(at: SocketAddr) -> Vec<SocketAddr> {
    // On Windows the computer's own name is asked about.
    let names = tokio::task::spawn_blocking(|| tls::names(&[])).await;
    let found = names.unwrap_or_default();
    found
        .iter()
        .filter_map(|name| name.parse::<IpAddr>().ok())
        .filter(|ip| !ip.is_loopback() && ip.is_ipv4() == at.is_ipv4())
        .map(|ip| SocketAddr::new(ip, at.port()))
        .collect()
}

async fn where_it_answers(now: &Now, access: &CallerAccess) -> String {
    if access.answers_at.is_none() {
        return "<p>У каси немає слухача. <a href=\"#slukhach\">Створіть його</a> — доступ, \
                налаштований тут, діятиме одразу.</p>"
            .into();
    }
    let Some(at) = now.at else {
        return "<p>Слухач зараз не відповідає нікому.</p>".into();
    };
    if at.ip().is_loopback() {
        return format!(
            "<p>Слухач відповідає лише програмам цього комп'ютера: {}</p>",
            mono(url(now.https, at))
        );
    }
    let mut text = format!(
        "<p>Слухач відповідає і програмам інших комп'ютерів: порт {}, {}. ",
        at.port(),
        if now.https { "HTTPS" } else { "HTTP" }
    );
    let addresses = addresses_for_others(at).await;
    if addresses.is_empty() {
        text.push_str("Мережевої адреси цього комп'ютера не знайдено.");
    } else {
        let listed: Vec<String> = addresses.iter().map(|a| mono(url(now.https, a))).collect();
        let _ = write!(text, "Адреса для них: {}", listed.join(" або "));
    }
    text.push_str("</p>");
    if !now.https {
        text.push_str(
            "<p class=\"small\">Канал — звичайний HTTP: чеки й ключі в мережі можна прочитати. \
             Лише для власної закритої мережі; інакше увімкніть HTTPS нижче.</p>",
        );
    }
    text
}

/// A form with one button that sets something `on` or off.
fn switch(base: &str, csrf: &str, action: &str, on: bool, label: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{base}/dostup/{action}\" class=\"row-form\">{csrf}\
         <input type=\"hidden\" name=\"on\" value=\"{}\"><div><button class=\"secondary\" \
         type=\"submit\">{label}</button></div></form>",
        u8::from(on)
    )
}

const NOBODY_IS_SERVED: &str =
    "Діючого ключа немає, тож запити каси зараз не приймаються ні від кого: створіть ключ.";

/// The card. `over` in it — the register is taken off the tax service's record: only what takes access
/// away is offered.
pub(super) async fn section(
    st: &AdminUiState,
    s: &AdminSettings,
    fiscal_number: &str,
    base: &str,
    csrf: &str,
) -> Result<String, CfgAdminError> {
    let main = &st.inner.main;
    let access = cfg::caller_access(&s.config, main, fiscal_number).await?;
    let certificate = admin_tls::tls_state(&s.config, main, fiscal_number)
        .await?
        .certificate;
    let over = deregistered::is_deregistered(main, fiscal_number)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("node mode: {e}")))?;
    let settings = &access.settings;
    let now = Now::of(st, &access, fiscal_number);
    let trouble = service(st).and_then(|p| p.why_not_serving(fiscal_number));
    let left = match access.answers_at {
        Some(at) => {
            let firewall = cfg::firewall_of(service(st));
            firewall
                .left_to_do(at.port(), settings.accept_network)
                .await
        }
        None => None,
    };

    let mut body = where_it_answers(&now, &access).await;
    if let Some(why) = &trouble {
        let _ = write!(body, "<p>Діє не так, як задано: {}</p>", esc(why));
    }
    if let Some(command) = &left {
        body.push_str(&firewall_block(command, settings.accept_network));
    }
    if over {
        body.push_str(
            "<p>Касу знято з обліку в ДПС: доступ до неї можна лише зменшувати.</p>",
        );
    }
    if settings.accept_network {
        let label = "Відповідати лише цьому комп'ютеру";
        body.push_str(&switch(base, csrf, "merezha", false, label));
        if trouble.is_some() && !now.on_network() && !over {
            let label = "Спробувати відповідати мережі ще раз";
            body.push_str(&switch(base, csrf, "merezha", true, label));
        }
    } else if !over {
        let label = "Приймати запити з мережі";
        body.push_str(&switch(base, csrf, "merezha", true, label));
    }
    body.push_str(&keys_block(base, csrf, &access, over));
    body.push_str(&origins_block(base, csrf, settings, over));
    body.push_str(&https_block(base, csrf, settings, certificate.as_ref()));

    Ok(format!(
        "<section class=\"card\" id=\"dostup\"><details{}><summary><h2>Доступ з мережі</h2>\
         <span class=\"now\">{}</span></summary>{body}<p class=\"small\">Кожна зміна діє одразу, \
         без перезапуску, і за відкритої зміни. Те саме — команди <span class=\"mono\">prro admin \
         set-network</span>, <span class=\"mono\">caller-key</span>, <span \
         class=\"mono\">set-caller-key-required</span>, <span class=\"mono\">set-origins</span>, \
         <span class=\"mono\">tls</span>.</p></details></section>",
        if left.is_some() || trouble.is_some() {
            " open"
        } else {
            ""
        },
        esc(&now.in_short(&access)),
    ))
}

fn firewall_block(command: &str, accepts: bool) -> String {
    let why = if accepts {
        "Брандмауер Windows не має правила, яке пропускає до слухача інші комп'ютери цієї мережі. \
         Щоб воно з'явилося, адміністратор виконує в командному рядку:"
    } else {
        "Правило брандмауера Windows для порту слухача ще є, хоча мережа вимкнена. Щоб прибрати \
         його, адміністратор виконує в командному рядку:"
    };
    format!(
        "<p class=\"banner warn\" role=\"alert\">{why}</p><p>{}</p>",
        mono(command)
    )
}

fn keys_block(base: &str, csrf: &str, access: &CallerAccess, over: bool) -> String {
    let settings = &access.settings;
    let mut text = String::from("<h3>Ключі програм</h3>");
    text.push_str(match (settings.accept_network, settings.key_required) {
        (true, _) => {
            "<p>Ключ потрібен кожному запиту, і з цього комп'ютера: каса приймає запити з \
             мережі.</p>"
        }
        (false, true) => "<p>Ключ потрібен кожному запиту, і з цього комп'ютера.</p>",
        (false, false) => "<p>Ключ не потрібен: програми цього комп'ютера працюють без нього.</p>",
    });
    if settings.asks_for_a_key() && access.live_keys() == 0 {
        let _ = write!(
            text,
            "<p class=\"banner warn\" role=\"alert\">{NOBODY_IS_SERVED}</p>"
        );
    }
    match (settings.accept_network, settings.key_required) {
        (false, false) => {
            let label = "Вимагати ключ і від програм цього комп'ютера";
            text.push_str(&switch(base, csrf, "kliuch-oboviazkovyi", true, label));
        }
        (false, true) if !over => {
            let label = "Не вимагати ключа";
            text.push_str(&switch(base, csrf, "kliuch-oboviazkovyi", false, label));
        }
        _ => {}
    }
    if !access.keys.is_empty() {
        text.push_str(
            "<div class=\"table-wrap\"><table><thead><tr><th>Ключ</th><th>Програма</th>\
             <th>Створено</th><th>Стан</th><th></th></tr></thead><tbody>",
        );
        for key in &access.keys {
            text.push_str(&key_row(base, csrf, key));
        }
        text.push_str("</tbody></table></div>");
    }
    if !over {
        let _ = write!(
            text,
            "<form method=\"post\" action=\"{base}/dostup/kliuch\" class=\"row-form\">{csrf}\
             <div><label for=\"klabel\">Для якої програми ключ</label>\
             <input id=\"klabel\" name=\"label\" maxlength=\"{MAX_LABEL_CHARS}\" required></div>\
             <div><button type=\"submit\">Створити ключ</button></div></form>\
             <p class=\"small\">Ключ показується один раз, одразу після створення: шлюз його не \
             зберігає. Один ключ — одній програмі, щоб відкликати його, не зачепивши інших.</p>"
        );
    }
    text
}

fn key_row(base: &str, csrf: &str, key: &CallerKey) -> String {
    let id = esc(&key.key_id);
    let (state, revoke) = match &key.revoked_at {
        Some(at) => (
            badge(
                &format!("відкликано {}", html::kyiv_str(at)),
                Tone::Neutral,
            ),
            String::new(),
        ),
        None => (
            badge("діє", Tone::Ok),
            format!(
                "<form method=\"post\" action=\"{base}/dostup/kliuch/{id}/vidklykaty\">{csrf}\
                 <button class=\"danger\" type=\"submit\">Відкликати</button></form>"
            ),
        ),
    };
    format!(
        "<tr><td class=\"mono\">{id}</td><td>{}</td><td>{}</td><td>{state}</td><td>{revoke}</td></tr>",
        esc(&key.label),
        esc(&html::kyiv_str(&key.created_at)),
    )
}

fn origins_block(base: &str, csrf: &str, settings: &CallerSettings, over: bool) -> String {
    let origins = &settings.allowed_origins;
    let mut text = String::from("<h3>Сторінки в браузері</h3>");
    if origins.is_empty() {
        text.push_str("<p>Жодній сторінці в браузері звертатися до каси не дозволено.</p>");
        if over {
            return text;
        }
    }
    let _ = write!(
        text,
        "<form method=\"post\" action=\"{base}/dostup/storinky\" class=\"row-form\">{csrf}\
         <div class=\"wide\"><label for=\"origins\">Адреси сторінок, яким дозволено звертатися, по \
         одній у рядку (до {MAX_ORIGINS})</label><textarea id=\"origins\" name=\"origins\" \
         rows=\"3\" cols=\"48\">{}</textarea></div>\
         <div><button type=\"submit\">Зберегти</button></div></form>\
         <p class=\"small\">Потрібно лише для касової програми, яка сама є сторінкою в браузері, — \
         і на цьому комп'ютері теж. Вигляд адреси: <span \
         class=\"mono\">https://shop.example</span>, без шляху. Перелік замінюється весь; \
         порожній — жодній.</p>",
        esc(&origins.join("\n"))
    );
    text
}

fn https_block(
    base: &str,
    csrf: &str,
    settings: &CallerSettings,
    certificate: Option<&Result<About, Wrong>>,
) -> String {
    let mut text = String::from("<h3>HTTPS</h3>");
    text.push_str(if settings.tls {
        "<p>Увімкнено: слухач говорить лише HTTPS, адреса в касових програмах починається з \
         <span class=\"mono\">https://</span>.</p>"
    } else {
        "<p>Вимкнено: слухач говорить звичайним HTTP.</p>"
    });
    match certificate {
        None => text.push_str("<p>Сертифіката ще немає.</p>"),
        Some(Err(e)) => {
            let _ = write!(
                text,
                "<p class=\"banner bad\" role=\"alert\">Сертифікат каси використати не можна: {}. \
                 Створіть новий або вкажіть свої файли.</p>",
                esc(&wrong_text(e))
            );
        }
        Some(Ok(about)) => text.push_str(&certificate_block(base, about)),
    }
    let name = |id: &str| {
        format!(
            "<div class=\"wide\"><label for=\"{id}\">Ім'я чи адреса, за якими звертаються програми \
             (необов'язково; кілька — через пробіл)</label><input id=\"{id}\" name=\"names\"></div>"
        )
    };
    if settings.tls {
        text.push_str(&switch(base, csrf, "https", false, "Вимкнути HTTPS"));
    } else {
        let _ = write!(
            text,
            "<form method=\"post\" action=\"{base}/dostup/https\" class=\"row-form\">{csrf}\
             <input type=\"hidden\" name=\"on\" value=\"1\">{}\
             <div><button class=\"secondary\" type=\"submit\">Увімкнути HTTPS</button></div></form>",
            if certificate.is_none() {
                name("tls-on")
            } else {
                String::new()
            }
        );
    }
    let _ = write!(
        text,
        "<form method=\"post\" action=\"{base}/dostup/https/onovyty\" class=\"row-form\">{csrf}{}\
         <div><button class=\"secondary\" type=\"submit\">Створити новий сертифікат</button></div>\
         </form>\
         <form method=\"post\" action=\"{base}/dostup/https/svii\" class=\"row-form\">{csrf}\
         <div class=\"wide\"><label for=\"tls-cert\">Свій сертифікат — файл на цьому комп'ютері \
         (PEM)</label><input id=\"tls-cert\" name=\"cert\" required></div>\
         <div class=\"wide\"><label for=\"tls-key\">Його закритий ключ — файл на цьому комп'ютері \
         (PEM, без пароля)</label><input id=\"tls-key\" name=\"key\" required></div>\
         <div><button class=\"secondary\" type=\"submit\">Використати свої файли</button></div>\
         </form>\
         <p class=\"small\">Після нового сертифіката касові програми мають прийняти саме його: \
         завантажте файл сертифіката і дайте його кожній. HTTPS не замінює ключа.</p>",
        name("tls-names")
    );
    text
}

fn certificate_block(base: &str, about: &About) -> String {
    let now = Utc::now();
    let end = match about.ends_soon(now) {
        true if about.valid_until <= now => {
            "<p class=\"banner bad\" role=\"alert\">Строк дії сертифіката скінчився: касові програми \
             його не приймають. Створіть новий або вкажіть свої файли.</p>"
        }
        true => {
            "<p class=\"banner warn\" role=\"alert\">Строк дії сертифіката скоро скінчиться. \
             Створіть новий або вкажіть свої файли і дайте сертифікат касовим програмам.</p>"
        }
        false => "",
    };
    format!(
        "<dl><dt>Сертифікат</dt><dd>{}</dd><dt>Діє до</dt><dd>{}</dd><dt>Для імен та адрес</dt>\
         <dd>{}</dd><dt>Відбиток SHA-256</dt><dd class=\"mono\">{}</dd></dl>{end}\
         <p><a class=\"btn secondary\" href=\"{base}/dostup/sertyfikat\">Завантажити сертифікат</a></p>",
        if about.self_made {
            "створений шлюзом"
        } else {
            "власний, встановлений людиною"
        },
        day(&about.valid_until),
        esc(&about.names.join(", ")),
        esc(&about.fingerprint),
    )
}

// ───────────────────────────── refusals ─────────────────────────────

/// A refusal of an action of this card in plain Ukrainian, with what to do next; `None` — it is of
/// another one.
pub(super) fn refusal_text(e: &CfgAdminError) -> Option<String> {
    use CfgAdminError as E;
    Some(match e {
        E::RegisterDeregistered(f) => format!(
            "Касу {f} знято з обліку в ДПС, і це остаточно: доступ до неї можна лише зменшувати — \
             вимкнути мережу, відкликати ключ, вимагати ключ, скоротити перелік сторінок. Нічого не \
             змінено."
        ),
        E::KeyRequiredOnNetwork(_) => "Каса приймає запити з мережі, а там ключ обов'язковий \
             завжди. Спершу натисніть «Відповідати лише цьому комп'ютеру». Нічого не змінено."
            .into(),
        E::TooManyCallerKeys(_, live) => format!(
            "Діючих ключів уже {live}, більше не можна. Спершу відкличте той, яким ніхто не \
             користується. Ключа не створено."
        ),
        E::CallerKeyNotFound(_, key_id) => format!(
            "Діючого ключа {key_id} у каси немає: його вже відкликано або не було. Стан ключів — у \
             таблиці. Нічого не змінено."
        ),
        E::InvalidCallerKeyLabel => format!(
            "Напишіть, для якої програми ключ: від 1 до {MAX_LABEL_CHARS} символів, в один рядок. \
             Ключа не створено."
        ),
        E::InvalidOrigin(origin, _) => format!(
            "«{origin}» — не адреса сторінки. Потрібно https://ім'я або https://ім'я:порт: без шляху \
             і «/» наприкінці, без «*», ім'я латиницею (або як його надсилає браузер, xn--…), порт \
             від 1 до 65535. Нічого не змінено."
        ),
        E::TooManyOrigins(given) => format!(
            "Сторінок може бути не більше {MAX_ORIGINS}, а в переліку {given}. Приберіть зайві. \
             Нічого не змінено."
        ),
        E::Certificate(wrong) => {
            format!("Сертифікат не прийнято: {}. Нічого не змінено.", wrong_text(wrong))
        }
        E::OwnCertificate(wrong) => format!(
            "Сертифікат, який є в каси, використати не можна: {}. Створіть новий або вкажіть свої \
             файли. Нічого не змінено.",
            wrong_text(wrong)
        ),
        E::CertificateLacksNames(names) => format!(
            "Сертифікат, який є в каси, не для {names}. Створіть новий з цим ім'ям або вкажіть свої \
             файли. Нічого не змінено."
        ),
        E::CertificateFile(path, e) => format!(
            "Файли сертифіката не записано ({}): {e}. Слухач працює, як працював. Перевірте місце на \
             диску й права служби на цю папку і повторіть.",
            path.display()
        ),
        _ => return None,
    })
}

fn wrong_text(wrong: &Wrong) -> String {
    match wrong {
        Wrong::Missing(path) => format!("файлу {} немає", path.display()),
        Wrong::Unreadable(path, e) => format!(
            "файл {} не читається ({e}); його має бути видно службі шлюзу",
            path.display()
        ),
        Wrong::NoCertificate(path) => format!(
            "у файлі {} немає сертифіката (PEM, «BEGIN CERTIFICATE»)",
            path.display()
        ),
        Wrong::Damaged(path, n) => {
            format!("сертифікат № {n} у файлі {} пошкоджено", path.display())
        }
        Wrong::NoKey(path) => format!(
            "у файлі {} немає закритого ключа, який можна прочитати (PEM; ключ під паролем треба \
             зберегти без пароля)",
            path.display()
        ),
        Wrong::NotAPair(_) => "закритий ключ — не від цього сертифіката".into(),
        Wrong::UnusableKey => "ключ чи сертифікат такого виду для HTTPS не підходить (підходять RSA, \
             ECDSA P-256 / P-384 та Ed25519)"
            .into(),
        Wrong::Ended(at) => format!("строк його дії скінчився {}", day(at)),
        Wrong::NotYet(at) => format!("він діє лише з {}", day(at)),
        Wrong::Name(name) => format!("«{name}» — не ім'я DNS латиницею і не адреса"),
        Wrong::NotMade(e) => format!("його не вдалося створити ({e})"),
    }
}

// ───────────────────────────── actions ─────────────────────────────

type Fields = HashMap<String, String>;

/// What a [`switch`] sent.
fn wanted(form: &Fields) -> Result<bool, String> {
    match form.get("on").map(String::as_str) {
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        _ => Err("Незрозуміло, увімкнути чи вимкнути: скористайтеся кнопкою. Нічого не змінено.".into()),
    }
}

/// The words of a field that takes several, by spaces, commas and lines.
fn words(form: &Fields, field: &str) -> Vec<String> {
    form.get(field)
        .map(String::as_str)
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// What a change of the listener is told with when it is saved and not in force; `None` — it is.
fn not_in_force(st: &AdminUiState, fiscal_number: &str) -> Option<String> {
    let Some(service) = service(st) else {
        return Some("Збережено; служба застосує це за кілька секунд.".into());
    };
    let why = service.why_not_serving(fiscal_number)?;
    Some(format!("Збережено, але ще не діє: {why}"))
}

/// [`NOBODY_IS_SERVED`] when that is so.
async fn nobody_is_served(
    st: &AdminUiState,
    s: &AdminSettings,
    fiscal_number: &str,
) -> Result<&'static str, String> {
    let access = cfg::caller_access(&s.config, &st.inner.main, fiscal_number).await;
    let access = access.map_err(|e| cfg_error_text(&e))?;
    let nobody = access.settings.asks_for_a_key() && access.live_keys() == 0;
    Ok(if nobody { NOBODY_IS_SERVED } else { "" })
}

/// `POST …/dostup/merezha` — `prro admin set-network`.
pub(super) async fn network_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    let run = |st: AdminUiState, s: AdminSettings, f: String, form: Fields| async move {
        let on = wanted(&form)?;
        let access = cfg::set_network_by(
            &s.config,
            &st.inner.main,
            &f,
            on,
            actor(),
            service(&st),
        )
        .await
        .map_err(|e| cfg_error_text(&e))?;
        if access.answers_at.is_none() {
            return Ok("Збережено. У каси ще немає слухача: створіть його в розділі «Слухач».".into());
        }
        if let Some(said) = not_in_force(&st, &f) {
            return Ok(said);
        }
        if !on {
            return Ok("Слухач каси відповідає лише програмам цього комп'ютера.".into());
        }
        Ok(format!(
            "Слухач каси відповідає і програмам інших комп'ютерів. Кожному запиту потрібен ключ. {}",
            nobody_is_served(&st, &s, &f).await?
        ))
    };
    change(st, fiscal_number, headers, form, run).await
}

/// `POST …/dostup/kliuch` — `prro admin caller-key add`. The answer is the one page the key is on.
pub(super) async fn key_add_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    let run = |st: AdminUiState, _s: AdminSettings, f: String, form: Fields| async move {
        let label = form.get("label").map(String::as_str).unwrap_or_default();
        let made = cfg::add_caller_key_by(&st.inner.main, &f, label, actor())
            .await
            .map_err(|e| cfg_error_text(&e))?;
        Ok(format!(
            "Ключ {} створено: {} — впишіть його в касову програму зараз (заголовок Authorization: \
             Bearer <ключ>). Більше його не буде показано: загублений ключ замінюють новим.",
            made.key_id, made.key
        ))
    };
    change(st, fiscal_number, headers, form, run).await
}

/// `POST …/dostup/kliuch/:key/vidklykaty` — `prro admin caller-key revoke`.
pub(super) async fn key_revoke_post(
    State(st): State<AdminUiState>,
    Path((fiscal_number, key_id)): Path<(String, String)>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    let run = |st: AdminUiState, s: AdminSettings, f: String, _: Fields| async move {
        let label = cfg::revoke_caller_key_by(&st.inner.main, &f, &key_id, actor())
            .await
            .map_err(|e| cfg_error_text(&e))?;
        Ok(format!(
            "Ключ {key_id} («{label}») відкликано: з ним більше нікого не обслужать. {}",
            nobody_is_served(&st, &s, &f).await?
        ))
    };
    change(st, fiscal_number, headers, form, run).await
}

/// `POST …/dostup/kliuch-oboviazkovyi` — `prro admin set-caller-key-required`.
pub(super) async fn key_required_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    let run = |st: AdminUiState, s: AdminSettings, f: String, form: Fields| async move {
        let on = wanted(&form)?;
        cfg::set_caller_key_required_by(&st.inner.main, &f, on, actor())
            .await
            .map_err(|e| cfg_error_text(&e))?;
        Ok(if on {
            format!(
                "Ключ потрібен кожному запиту, і з цього комп'ютера. {}",
                nobody_is_served(&st, &s, &f).await?
            )
        } else {
            "Програми цього комп'ютера працюють без ключа.".to_string()
        })
    };
    change(st, fiscal_number, headers, form, run).await
}

/// `POST …/dostup/storinky` — `prro admin set-origins`.
pub(super) async fn origins_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    let run = |st: AdminUiState, _s: AdminSettings, f: String, form: Fields| async move {
        let listed = cfg::set_origins_by(&st.inner.main, &f, &words(&form, "origins"), actor())
            .await
            .map_err(|e| cfg_error_text(&e))?;
        Ok(if listed.is_empty() {
            "Жодній сторінці в браузері звертатися до каси не дозволено.".to_string()
        } else {
            format!("До каси можуть звертатися сторінки: {}.", listed.join(", "))
        })
    };
    change(st, fiscal_number, headers, form, run).await
}

/// What a change of the certificate or of HTTPS is told with.
fn https_told(st: &AdminUiState, fiscal_number: &str, done: &str, about: &About) -> String {
    let said = not_in_force(st, fiscal_number).unwrap_or_else(|| done.to_string());
    format!(
        "{said} Сертифікат діє до {}, відбиток SHA-256: {}",
        day(&about.valid_until),
        about.fingerprint
    )
}

/// `POST …/dostup/https` — `prro admin tls on` / `off`.
pub(super) async fn https_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    let run = |st: AdminUiState, _s: AdminSettings, f: String, form: Fields| async move {
        let main = &st.inner.main;
        if !wanted(&form)? {
            admin_tls::tls_off_by(main, &f, actor(), service(&st))
                .await
                .map_err(|e| cfg_error_text(&e))?;
            let done = "HTTPS вимкнено: слухач говорить звичайним HTTP. Змініть адресу в касових \
                        програмах на http://.";
            return Ok(not_in_force(&st, &f).unwrap_or_else(|| done.to_string()));
        }
        let names = words(&form, "names");
        let about = admin_tls::tls_on_by(main, &f, &names, actor(), service(&st))
            .await
            .map_err(|e| cfg_error_text(&e))?;
        let done = "HTTPS увімкнено. Змініть адресу в касових програмах на https:// і дайте їм \
                    сертифікат каси.";
        Ok(https_told(&st, &f, done, &about))
    };
    change(st, fiscal_number, headers, form, run).await
}

/// `POST …/dostup/https/onovyty` — `prro admin tls renew`.
pub(super) async fn certificate_renew_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    let run = |st: AdminUiState, _s: AdminSettings, f: String, form: Fields| async move {
        let names = words(&form, "names");
        let about = admin_tls::renew_by(&st.inner.main, &f, &names, actor(), service(&st))
            .await
            .map_err(|e| cfg_error_text(&e))?;
        let done = "Створено новий сертифікат каси. Дайте його касовим програмам.";
        Ok(https_told(&st, &f, done, &about))
    };
    change(st, fiscal_number, headers, form, run).await
}

/// `POST …/dostup/https/svii` — `prro admin tls use-files`: two files of this computer, named by their
/// paths. Nothing is uploaded.
pub(super) async fn certificate_files_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    let run = |st: AdminUiState, _s: AdminSettings, f: String, form: Fields| async move {
        let path = |field: &str| match form.get(field).map(|p| p.trim()) {
            Some(path) if !path.is_empty() => Ok(path.to_string()),
            _ => Err("Вкажіть обидва файли: сертифікат і його закритий ключ. Нічого не змінено."),
        };
        let (cert, key) = (path("cert")?, path("key")?);
        let about = admin_tls::use_files_by(
            &st.inner.main,
            &f,
            FilePath::new(&cert),
            FilePath::new(&key),
            actor(),
            service(&st),
        )
        .await
        .map_err(|e| cfg_error_text(&e))?;
        let done = "Встановлено ваш сертифікат каси.";
        Ok(https_told(&st, &f, done, &about))
    };
    change(st, fiscal_number, headers, form, run).await
}

/// `GET …/dostup/sertyfikat` — `prro admin tls export-cert`: the PUBLIC certificate as a file.
pub(super) async fn certificate_file(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let pem = match admin_tls::public_cert(&st.inner.main, &fiscal_number).await {
        Ok((pem, _)) => pem,
        Err(e) => {
            let why = match &e {
                CfgAdminError::Certificate(wrong) => {
                    format!("Сертифіката не завантажено: {}.", wrong_text(wrong))
                }
                other => cfg_error_text(other),
            };
            return render(&st, &sess, &fiscal_number, Some(Err(why))).await;
        }
    };
    let safe_fn: String = fiscal_number
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let file = format!("attachment; filename=\"prro-{safe_fn}.pem\"");
    let of_a_file = [
        (header::CONTENT_TYPE, "application/x-pem-file".to_string()),
        (header::CONTENT_DISPOSITION, file),
    ];
    (of_a_file, pem).into_response()
}
