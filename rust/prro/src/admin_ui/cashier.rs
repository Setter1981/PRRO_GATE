//! "Додати касира": a cashier with their key — a path on this computer, or a key file
//! uploaded into the gateway's keys folder — registered through THE function
//! `prro admin add-operator` uses ([`admin::register_operator`]): the certificate fetched
//! from the CA when the key file carries none, the key opened with the service's own
//! loader, the same checks, the same insert and audit rows.
//!
//! The key password and the key file pass through once: they are never logged, never in an
//! audit payload, never put back on a page (the password field is never pre-filled); the
//! form's bytes are wiped when dropped ([`forms::Part`]).
//!
//! An uploaded file is accepted only if it looks like a key container (JKS, PFX / ZS2,
//! Key-6 — the formats the loader opens, recognised by content), is at most
//! [`MAX_KEY_BYTES`], and its name is a plain file name. It is written into the keys folder
//! as a NEW file (an existing file is never overwritten), readable by the service's user
//! only (0600 on Unix), and removed again if the cashier is not registered.

use std::path::{Path as FsPath, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use zeroize::Zeroizing;

use super::forms;
use super::glossary::Tone;
use super::html::{self, esc, kyiv, RegisterTab};
use super::pages::{cert_info, internal_error, key_badge, now, session, signed_in_page, to_login};
use super::security::Session;
use super::settings::{begin_change, listener_note, notice, post_guard};
use super::{AdminUiState, AUDIT_ACTOR, MAX_KEY_BYTES};
use crate::admin::{
    register_operator, AddOperatorInput, AdminError, KeyRefusal, RegisterOperatorError,
};
use crate::db::repositories::fiscal_number_config;
use crate::runtime::bindings::KeyLoadFailure;

/// What the person typed, put back into the form after a refusal. Never the password.
#[derive(Default)]
struct Typed {
    name: String,
    inn: String,
    key_path: String,
}

fn form_html(fiscal_number: &str, sess: &Session, typed: &Typed) -> String {
    format!(
        "<div class=\"card\"><form method=\"post\" action=\"/kasa/{f}/kasyr\" \
         enctype=\"multipart/form-data\" class=\"stack\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <div><label for=\"nm\">Ім'я касира</label>\
         <input id=\"nm\" name=\"name\" value=\"{name}\" required></div>\
         <div><label for=\"inn\">ІПН касира</label>\
         <input id=\"inn\" name=\"inn\" inputmode=\"numeric\" value=\"{inn}\" required></div>\
         <fieldset><legend>Ключ касира — одне з двох</legend>\
         <div><label for=\"kf\">Файл ключа (JKS, PFX, ZS2 або Key-6, до {kib} КіБ) — буде \
         збережено в теці ключів шлюзу</label>\
         <input id=\"kf\" name=\"key_file\" type=\"file\"></div>\
         <div><label for=\"kp\">або шлях до файлу ключа на цьому комп'ютері</label>\
         <input id=\"kp\" name=\"key_path\" value=\"{path}\"></div></fieldset>\
         <div><label for=\"pw\">Пароль до ключа</label>\
         <input id=\"pw\" name=\"password\" type=\"password\" autocomplete=\"off\" required></div>\
         <div><button type=\"submit\">Перевірити ключ і додати касира</button></div></form>\
         <p class=\"small\">Перед збереженням шлюз відкриває ключ так само, як під час \
         запуску служби. Якщо у файлі ключа немає сертифіката, шлюз один раз отримає його в \
         АЦСК (потрібен інтернет) і збереже поруч із ключем.</p></div>",
        f = esc(fiscal_number),
        csrf = esc(&sess.csrf),
        name = esc(&typed.name),
        inn = esc(&typed.inn),
        path = esc(&typed.key_path),
        kib = MAX_KEY_BYTES / 1024,
    )
}

async fn form_page(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
    typed: &Typed,
    refusal: Option<&str>,
) -> Response {
    let mut body = format!(
        "{}<h1>Касири каси</h1>",
        html::register_head(fiscal_number, RegisterTab::Cashiers)
    );
    if let Some(m) = refusal {
        body.push_str(&notice(m, Tone::Bad));
    }
    match cashiers_html(st, sess, fiscal_number).await {
        Ok(list) => body.push_str(&list),
        Err(r) => return r,
    }
    body.push_str("<h2>Додати касира</h2>");
    body.push_str(&form_html(fiscal_number, sess, typed));
    let mut resp = signed_in_page(st, sess, "Додати касира", false, &body).await;
    if refusal.is_some() && resp.status() == StatusCode::OK {
        *resp.status_mut() = StatusCode::BAD_REQUEST;
    }
    resp
}

fn not_found(sess: &Session, fiscal_number: &str) -> Response {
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

/// `GET /kasa/:fn/kasyr`.
pub(super) async fn form(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    match fiscal_number_config::get(&st.inner.main, &fiscal_number).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(&sess, &fiscal_number),
        Err(e) => return internal_error("fiscal_number_config", &e),
    }
    form_page(&st, &sess, &fiscal_number, &Typed::default(), None).await
}

/// A file name for the keys folder: a plain name — no folder, no drive, nothing Windows
/// would read differently — or the refusal.
pub fn upload_name(raw: &str) -> Result<String, &'static str> {
    const NOT_A_NAME: &str = "Назва файлу ключа має бути просто назвою файлу — без теки, \
                              диска чи спеціальних символів. Перейменуйте файл і спробуйте ще раз.";
    let name = raw.trim();
    if name.is_empty() {
        return Err("Оберіть файл ключа.");
    }
    if name.chars().count() > 128
        || name.starts_with('.')
        || name.ends_with('.')
        || name.ends_with(' ')
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return Err(NOT_A_NAME);
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return Err(NOT_A_NAME);
    }
    Ok(name.to_string())
}

/// Write an uploaded key file into `dir` as a NEW file named `name` (0600 on Unix; the
/// folder, when created here, 0700). Returns its absolute path.
pub(super) fn save_upload(dir: &FsPath, name: &str, data: &[u8]) -> Result<PathBuf, String> {
    use std::io::Write;
    let failed = |what: &str, e: std::io::Error| {
        tracing::error!(target: "prro::admin_ui", what, error = %e, "saving an uploaded key file");
        "Не вдалося зберегти файл ключа в теці ключів — подробиці в журналі служби.".to_string()
    };
    if !dir.is_dir() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(dir)
            .map_err(|e| failed("create keys folder", e))?;
    }
    let dir = std::path::absolute(dir).map_err(|e| failed("keys folder path", e))?;
    let dest = dir.join(name);
    // A plain name joined to the folder stays in it — checked again, not assumed.
    if dest.parent() != Some(dir.as_path())
        || dest.file_name().and_then(|n| n.to_str()) != Some(name)
    {
        return Err("Назва файлу ключа недопустима.".to_string());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = match opts.open(&dest) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "У теці ключів уже є файл «{name}». Шлюз не перезаписує ключі: перейменуйте \
                 файл або вкажіть шлях до наявного."
            ))
        }
        Err(e) => return Err(failed("create key file", e)),
    };
    if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&dest);
        return Err(failed("write key file", e));
    }
    Ok(dest)
}

/// The loader's refusal in the person's words.
pub(super) fn key_refusal_text(r: &KeyRefusal) -> String {
    match r {
        KeyRefusal::Expired { valid_to } => format!(
            "Сертифікат ключа закінчився {} (Київ) — касира не додано.",
            kyiv(*valid_to)
        ),
        KeyRefusal::NotUsable(KeyLoadFailure::FileNotFound(_)) => {
            "Файл ключа не знайдено або його не вдалося прочитати — перевірте шлях.".to_string()
        }
        KeyRefusal::NotUsable(KeyLoadFailure::WrongPassword(_)) => {
            "Невірний пароль до ключа.".to_string()
        }
        KeyRefusal::NotUsable(KeyLoadFailure::Other(msg)) => {
            let m = msg.to_ascii_lowercase();
            if m.contains("wrong password") {
                "Невірний пароль до ключа (або файл ключа пошкоджений).".to_string()
            } else if m.contains("unrecognised container format") {
                "Файл не є ключем, який шлюз уміє відкрити (JKS, PFX, ZS2, Key-6).".to_string()
            } else if m.contains("no signing certificate") {
                "У ключі немає сертифіката для підпису.".to_string()
            } else {
                format!("Ключ не вдалося відкрити: {msg}")
            }
        }
    }
}

pub(super) fn admin_error_text(e: &AdminError) -> String {
    match e {
        AdminError::EmptyArgument(what) => format!(
            "Поле «{}» не може бути порожнім.",
            match *what {
                "inn" => "ІПН касира",
                "name" => "Ім'я касира",
                "key-path" => "Ключ",
                other => other,
            }
        ),
        AdminError::EmptyPassword => "Вкажіть пароль до ключа.".to_string(),
        AdminError::FiscalNumberNotInConfig(f) => format!("Каси {f} у шлюзі немає."),
        AdminError::DuplicateActiveCashier(_) => {
            "Цей касир (ІПН) уже зареєстрований на цій касі.".to_string()
        }
        AdminError::OperatorKeyOfAnotherPerson {
            holder_last4,
            cashier_last4,
        } => format!(
            "Сертифікат ключа видано іншій особі (податковий номер …{holder_last4}), а не цьому \
             касиру (…{cashier_last4}) — касира не додано. Додайте касира під податковим номером \
             власника сертифіката або візьміть власний ключ цього касира."
        ),
        AdminError::Infrastructure(detail) => {
            if detail.contains("could not be fetched from the CA") {
                // The link or the CA: the person is told, it is no fault of the gateway.
                tracing::info!(target: "prro::admin_ui", error = %detail, "adding a cashier failed");
                "У файлі ключа немає сертифіката, і отримати його в АЦСК не вдалося — \
                 перевірте зв'язок з інтернетом і спробуйте ще раз."
                    .to_string()
            } else {
                tracing::error!(target: "prro::admin_ui", error = %detail, "adding a cashier failed");
                "Не вдалося додати касира — подробиці в журналі служби.".to_string()
            }
        }
        other => other.to_string(),
    }
}

/// `POST /kasa/:fn/kasyr` (multipart) — `prro admin add-operator`.
pub(super) async fn post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if session(&st, &headers).is_none() {
        return to_login();
    }
    let parsed = forms::boundary(&headers)
        .ok_or("Форму надіслано в незрозумілому вигляді. Оновіть сторінку й спробуйте ще раз.")
        .and_then(|b| forms::parse(&body, &b));
    drop(body);
    let form = match parsed {
        Ok(m) => m,
        Err(m) => {
            // Without a readable form there is no CSRF token either: refused as forged.
            return super::forbidden(m);
        }
    };
    let (sess, s) = match post_guard(&st, &headers, form.text("csrf")).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let typed = Typed {
        name: form.text("name").unwrap_or_default().trim().to_string(),
        inn: form.text("inn").unwrap_or_default().trim().to_string(),
        key_path: form.text("key_path").unwrap_or_default().trim().to_string(),
    };
    let password: Zeroizing<Vec<u8>> = Zeroizing::new(
        form.part("password")
            .map(|p| p.data.to_vec())
            .unwrap_or_default(),
    );
    let upload = form.part("key_file").filter(|p| {
        p.filename.as_deref().is_some_and(|n| !n.trim().is_empty()) || !p.data.is_empty()
    });

    macro_rules! refuse {
        ($m:expr) => {
            return form_page(&st, &sess, &fiscal_number, &typed, Some($m)).await
        };
    }
    if password.is_empty() || password.iter().all(|b| b.is_ascii_whitespace()) {
        refuse!("Вкажіть пароль до ключа.");
    }
    if upload.is_some() && !typed.key_path.is_empty() {
        refuse!("Вкажіть щось одне: файл ключа або шлях до нього.");
    }
    if upload.is_none() && typed.key_path.is_empty() {
        refuse!("Оберіть файл ключа або вкажіть шлях до нього.");
    }
    // An upload is looked at before anything is written.
    let upload_as = match upload {
        None => None,
        Some(p) => {
            let name = match upload_name(p.filename.as_deref().unwrap_or_default()) {
                Ok(n) => n,
                Err(m) => refuse!(m),
            };
            if p.data.len() > MAX_KEY_BYTES {
                refuse!(&format!(
                    "Файл ключа завеликий: ключ займає кілька кілобайтів, а прийнято не більше \
                     {} КіБ. Перевірте, що обрано саме файл ключа.",
                    MAX_KEY_BYTES / 1024
                ));
            }
            if prro_crypto::interop::prro::containers::detect_format(&p.data).is_none() {
                refuse!("Файл не схожий на ключ, який шлюз уміє відкрити (JKS, PFX, ZS2, Key-6).");
            }
            Some(name)
        }
    };

    let changing = match begin_change(&st, s).await {
        Ok(c) => c,
        Err(m) => refuse!(&m),
    };
    let (key_path, saved) = match (upload, upload_as) {
        (Some(p), Some(name)) => match save_upload(&s.keys_dir, &name, &p.data) {
            Ok(path) => (path.display().to_string(), Some(path)),
            Err(m) => {
                drop(changing);
                refuse!(&m);
            }
        },
        _ => (typed.key_path.clone(), None),
    };
    // The certificate the CA would be asked for is kept beside the key: if it is not
    // there yet and the cashier is not registered, a fetched one goes with the upload.
    let cer_before = saved
        .as_ref()
        .and_then(|k| crate::crypto::key_file::certificate_path(k))
        .filter(|c| !c.exists());
    let input = AddOperatorInput {
        operator_id: typed.inn.clone(),
        name: typed.name.clone(),
        key_path: key_path.clone(),
        fiscal_number: fiscal_number.clone(),
        password,
    };
    let result = register_operator(
        &st.inner.main,
        &st.inner.secure,
        s.provider.as_ref(),
        s.loader.as_ref(),
        input,
        now(&st),
        Some(AUDIT_ACTOR),
    )
    .await;
    let key = match result {
        Ok(k) => k,
        Err(e) => {
            if let Some(path) = &saved {
                let _ = std::fs::remove_file(path);
                if let Some(cer) = &cer_before {
                    let _ = std::fs::remove_file(cer);
                }
            }
            drop(changing);
            let m = match &e {
                RegisterOperatorError::Key(r) => key_refusal_text(r),
                RegisterOperatorError::Admin(a) => admin_error_text(a),
            };
            refuse!(&m);
        }
    };
    drop(changing);

    let now = now(&st);
    let mut info = String::from("<dl>");
    match cert_info(&key.cert_der) {
        Some(c) => {
            info.push_str(&format!(
                "<dt>Власник ключа</dt><dd>{}</dd><dt>Видав (АЦСК)</dt><dd>{}</dd>",
                esc(&c.holder),
                esc(&c.issuer)
            ));
            info.push_str(&format!(
                "<dt>Дійсний</dt><dd>{}{}</dd>",
                c.valid_from
                    .map(|f| format!("<div class=\"small\">з {}</div>", esc(&kyiv(f))))
                    .unwrap_or_default(),
                key_badge(c.valid_to.or(key.valid_to), now)
            ));
            if let Some(k) = &c.key_id {
                info.push_str(&format!(
                    "<dt>Ідентифікатор ключа</dt><dd class=\"mono\">{}</dd>",
                    esc(k)
                ));
            }
            info.push_str(&format!(
                "<dt>Серійний № сертифіката</dt><dd class=\"mono\">{}</dd>",
                esc(&c.serial)
            ));
        }
        None => info.push_str(&format!(
            "<dt>Дійсний</dt><dd>{}</dd>",
            key_badge(key.valid_to, now)
        )),
    }
    info.push_str(&format!(
        "<dt>Касир</dt><dd>{}<div class=\"small mono\">ІПН {}</div></dd></dl>",
        esc(&typed.name),
        esc(&typed.inn)
    ));
    let fetched = if key.fetched_certificate.is_some() {
        "<p>Сертифіката у файлі ключа не було — його отримано в АЦСК і збережено поруч із \
         ключем.</p>"
    } else {
        ""
    };
    let stored = if saved.is_some() {
        "<p>Файл ключа збережено в теці ключів шлюзу.</p>"
    } else {
        ""
    };
    let f = esc(&fiscal_number);
    let body = format!(
        "{}<h1>Касира додано</h1>{}\
         <div class=\"card\">{info}{fetched}{stored}\
         <p>Шлюз підхопить касира сам за кілька секунд — без перезапуску. Якщо на касі \
         відкрита зміна, доданий касир може працювати одразу; заміна основного касира \
         настає після закриття зміни.</p>{}</div>\
         <p class=\"pager\"><a href=\"/kasa/{f}\">До каси →</a></p>",
        html::register_head(&fiscal_number, RegisterTab::Cashiers),
        notice(
            &format!("Ключ відкрито, касира додано до каси {fiscal_number}."),
            Tone::Ok
        ),
        listener_note(&st, s, &fiscal_number).await,
    );
    signed_in_page(&st, &sess, "Касира додано", false, &body).await
}

// ─────────────── the register's cashiers: renew a key, remove a cashier ───────────────
//
// THE functions of `prro admin renew-operator-key` / `remove-operator`
// (`crate::cashier_keys`), inside the service: the switch and the removal run under the
// register's write lease. The password passes through once, as in "Додати касира".

use crate::cashier_keys::{self, Lease, Refusal, RenewInput, SwitchOutcome};
use crate::db::repositories::operators;

/// The lease the page runs a switch or a removal under.
fn page_lease(st: &AdminUiState) -> Lease<'_> {
    match st.inner.actions.as_ref() {
        Some(runner) => Lease::Take(runner.app()),
        // No service behind the page (tests without the runner): nothing else writes.
        None => Lease::Held,
    }
}

fn refusal_text(r: &Refusal) -> String {
    match r {
        Refusal::Key(k) => key_refusal_text(k).replace("касира не додано", "ключ не додано"),
        Refusal::EmptyPassword => "Вкажіть пароль до ключа.".to_string(),
        Refusal::EmptyArgument(_) => "Заповніть усі поля.".to_string(),
        Refusal::RegisterUnknown => "Такої каси в шлюзі немає.".to_string(),
        Refusal::NotACashierHere => "Цей касир не працює на цій касі.".to_string(),
        Refusal::PersonUnknown => "У сертифікаті нового ключа не зазначено податковий номер \
             власника — шлюз не може перевірити, що це ключ цього касира."
            .to_string(),
        Refusal::AnotherPerson => {
            "Новий ключ належить іншій особі, а не цьому касиру. Ключ не додано.".to_string()
        }
        Refusal::SameKey => "Це той самий ключ, що й зараз у касира.".to_string(),
        Refusal::OpenShift { fiscal_number } => format!(
            "Касир має відкриту ним зміну на касі {fiscal_number} — вилучення залишило б її \
             без касира. Спершу закрийте зміну (Z-звіт)."
        ),
        Refusal::LastCashier { fiscal_number } => format!(
            "Це останній касир каси {fiscal_number} — каса залишилася б без касира. Спершу \
             додайте іншого касира."
        ),
        Refusal::AlreadyPrimary => "Цей касир уже основний на цій касі.".to_string(),
    }
}

/// `GET /kasa/:fn/kasyr/:inn/osnovnyi` — the confirmation step of "Зробити основним".
pub(super) async fn primary_confirm(
    State(st): State<AdminUiState>,
    Path((fiscal_number, inn)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let f = esc(&fiscal_number);
    let i = esc(&inn);
    let body = format!(
        "{head}<h1>Зробити касира основним?</h1>\
         <div class=\"card\"><p>Касир з ІПН <span class=\"mono\">{i}</span> стане основним \
         касиром каси {f}: його ключем шлюз підписуватиме все, що не названо іншим касиром \
         (відновлення, досилання, автоматичний Z, запит офлайн-кодів). Якщо на касі відкрита \
         зміна, він стане основним після її закриття — документи відкритої зміни не змінюють \
         підписанта.</p>\
         <form method=\"post\" action=\"/kasa/{f}/kasyr/{i}/osnovnyi\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <button type=\"submit\">Так, зробити основним</button></form></div>",
        head = html::register_head(&fiscal_number, RegisterTab::Cashiers),
        csrf = esc(&sess.csrf),
    );
    signed_in_page(&st, &sess, "Основний касир", false, &body).await
}

/// `POST /kasa/:fn/kasyr/:inn/osnovnyi` — `prro admin set-primary-operator`.
pub(super) async fn primary_post(
    State(st): State<AdminUiState>,
    Path((fiscal_number, inn)): Path<(String, String)>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<std::collections::HashMap<String, String>>,
) -> Response {
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let changing = match begin_change(&st, s).await {
        Ok(c) => c,
        Err(m) => return form_page(&st, &sess, &fiscal_number, &Typed::default(), Some(&m)).await,
    };
    let result = cashier_keys::set_primary(
        &st.inner.main,
        &st.inner.secure,
        &fiscal_number,
        &inn,
        page_lease(&st),
        false,
        Some(AUDIT_ACTOR),
    )
    .await;
    drop(changing);
    let done = match result {
        Err(e) => {
            let m = format!("Касир {inn}: {}", change_error_text(&e));
            return form_page(&st, &sess, &fiscal_number, &Typed::default(), Some(&m)).await;
        }
        Ok(cashier_keys::PrimaryOutcome::Changed { .. }) => format!(
            "Касир {inn} — основний касир каси {fiscal_number}. Шлюз підхопить зміну сам за \
             кілька секунд."
        ),
        Ok(cashier_keys::PrimaryOutcome::Staged) => format!(
            "На касі {fiscal_number} відкрита зміна: касир {inn} стане основним після її \
             закриття. Цю зміну можна скасувати на сторінці касирів."
        ),
    };
    form_page_with(&st, &sess, &fiscal_number, &done).await
}

/// `POST /kasa/:fn/kasyr-osnovnyi/skasuvannia` — `set-primary-operator --cancel`.
pub(super) async fn primary_cancel(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<std::collections::HashMap<String, String>>,
) -> Response {
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let changing = match begin_change(&st, s).await {
        Ok(c) => c,
        Err(m) => return form_page(&st, &sess, &fiscal_number, &Typed::default(), Some(&m)).await,
    };
    let result = cashier_keys::cancel_primary_change(
        &st.inner.main,
        &st.inner.secure,
        &fiscal_number,
        page_lease(&st),
        Some(AUDIT_ACTOR),
    )
    .await;
    drop(changing);
    match result {
        Ok(true) => {
            form_page_with(
                &st,
                &sess,
                &fiscal_number,
                "Зміну основного касира скасовано.",
            )
            .await
        }
        Ok(false) => {
            form_page_with(
                &st,
                &sess,
                &fiscal_number,
                "Зміни основного касира не заплановано.",
            )
            .await
        }
        Err(e) => {
            let m = change_error_text(&e);
            form_page(&st, &sess, &fiscal_number, &Typed::default(), Some(&m)).await
        }
    }
}

/// The cashiers page with a notice of what was done.
async fn form_page_with(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
    done: &str,
) -> Response {
    let mut body = format!(
        "{}<h1>Касири каси</h1>{}",
        html::register_head(fiscal_number, RegisterTab::Cashiers),
        notice(done, Tone::Ok)
    );
    match cashiers_html(st, sess, fiscal_number).await {
        Ok(list) => body.push_str(&list),
        Err(r) => return r,
    }
    signed_in_page(st, sess, "Касири каси", false, &body).await
}

fn change_error_text(e: &cashier_keys::ChangeError) -> String {
    match e {
        cashier_keys::ChangeError::Refused(r) => refusal_text(r),
        cashier_keys::ChangeError::Infra(detail) => {
            tracing::error!(target: "prro::admin_ui", error = %detail, "a cashier change failed");
            "Не вдалося виконати — подробиці в журналі служби.".to_string()
        }
    }
}

/// Why a staged key could not be switched to, in the person's words (`next_problem`).
fn problem_text(p: &str) -> String {
    match p {
        "FileNotFound" => "файл ключа не знайдено".to_string(),
        "WrongPassword" => "пароль не підходить".to_string(),
        "AnotherPerson" => "ключ належить іншій особі".to_string(),
        "PersonUnknown" => "у сертифікаті немає податкового номера власника".to_string(),
        p if p.starts_with("Expired") => "сертифікат ключа закінчився".to_string(),
        other => format!("ключ не відкривається ({other})"),
    }
}

/// The cashiers of a register with their keys, a "new key" form and a "remove" link each.
async fn cashiers_html(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
) -> Result<String, Response> {
    let rows = operators::list_all(&st.inner.secure)
        .await
        .map_err(|e| internal_error("operators", &e))?;
    let certs: Vec<(String, Vec<u8>)> = st
        .inner
        .registry
        .as_ref()
        .and_then(|live| {
            live.current()
                .get(fiscal_number)
                .map(|b| b.loaded_operator_certs())
        })
        .unwrap_or_default();
    let now = now(st);
    let f = esc(fiscal_number);
    let staged_primary = operators::staged_primary(&st.inner.secure, fiscal_number)
        .await
        .map_err(|e| internal_error("operators", &e))?;
    let mut out = String::from("<h2>Касири каси</h2>");
    for row in rows
        .iter()
        .filter(|r| r.is_active && r.fiscal_number == fiscal_number)
    {
        let inn = esc(&row.operator_id);
        let current = certs
            .iter()
            .find(|(id, _)| id == &row.operator_id)
            .and_then(|(_, der)| cert_info(der))
            .and_then(|c| c.valid_to);
        let staged = operators::staged_key(&st.inner.secure, row.id)
            .await
            .map_err(|e| internal_error("operators", &e))?;
        let next = match &staged {
            None => "<dd>немає</dd>".to_string(),
            Some(k) => {
                let until = k
                    .valid_to
                    .as_deref()
                    .and_then(html::parse_utc)
                    .map(|t| format!("дійсний до {}", esc(&kyiv(t))))
                    .unwrap_or_else(|| "додано".to_string());
                match &k.problem {
                    None => format!(
                        "<dd>{until}. Стане поточним, щойно в касира не буде відкритої ним \
                         зміни (одразу після її закриття, найпізніше — на відкритті наступної).\
                         </dd>"
                    ),
                    Some(p) => format!(
                        "<dd>{until}.{}</dd>",
                        notice(
                            &format!(
                                "Перейти на новий ключ не вдалося: {}. Працює старий ключ. \
                                 Додайте новий ключ ще раз.",
                                problem_text(p)
                            ),
                            Tone::Bad
                        )
                    ),
                }
            }
        };
        out.push_str(&format!(
            "<div class=\"card\"><h3>{name}{primary}</h3><dl>\
             <dt>ІПН</dt><dd class=\"mono\">{inn}</dd>\
             <dt>Поточний ключ</dt><dd>{badge}</dd>\
             <dt>Наступний ключ</dt>{next}</dl>\
             <details><summary>Новий ключ касира</summary>\
             <form method=\"post\" action=\"/kasa/{f}/kasyr/{inn}/klyuch\" \
             enctype=\"multipart/form-data\" class=\"stack\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <div><label>Файл нового ключа (JKS, PFX, ZS2 або Key-6)</label>\
             <input name=\"key_file\" type=\"file\"></div>\
             <div><label>або шлях до файлу на цьому комп'ютері</label>\
             <input name=\"key_path\"></div>\
             <div><label>Пароль до нового ключа</label>\
             <input name=\"password\" type=\"password\" autocomplete=\"off\" required></div>\
             <div><button type=\"submit\">Перевірити і додати новий ключ</button></div>\
             <p class=\"small\">Новий ключ має бути зареєстрований у податковій (форма \
             5-ПРРО) до першої зміни касира з ним — шлюз цього не робить і не \
             перевіряє. Ключ має належати цьому ж касиру (податковий номер у сертифікаті).</p>\
             </form></details>\
             {primary_action}\
             <p><a href=\"/kasa/{f}/kasyr/{inn}/vyluchennia\">Вилучити касира з каси…</a></p>\
             </div>",
            name = esc(&row.name),
            primary = if row.is_primary {
                " · основний"
            } else {
                ""
            },
            primary_action = if row.is_primary {
                String::new()
            } else if staged_primary.as_ref().map(|(id, _)| *id) == Some(row.id) {
                format!(
                    "<p><b>Стане основним після закриття зміни.</b></p>\
                     <form method=\"post\" action=\"/kasa/{f}/kasyr-osnovnyi/skasuvannia\">\
                     <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
                     <button class=\"secondary\" type=\"submit\">Скасувати зміну основного касира</button></form>",
                    esc(&sess.csrf)
                )
            } else {
                format!("<p><a href=\"/kasa/{f}/kasyr/{inn}/osnovnyi\">Зробити основним…</a></p>")
            },
            badge = key_badge(current, now),
            csrf = esc(&sess.csrf),
        ));
    }
    Ok(out)
}

/// `POST /kasa/:fn/kasyr/:inn/klyuch` (multipart) — `prro admin renew-operator-key`.
pub(super) async fn renew_post(
    State(st): State<AdminUiState>,
    Path((fiscal_number, inn)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if session(&st, &headers).is_none() {
        return to_login();
    }
    let parsed = forms::boundary(&headers)
        .ok_or("Форму надіслано в незрозумілому вигляді. Оновіть сторінку й спробуйте ще раз.")
        .and_then(|b| forms::parse(&body, &b));
    drop(body);
    let form = match parsed {
        Ok(m) => m,
        Err(m) => return super::forbidden(m),
    };
    let (sess, s) = match post_guard(&st, &headers, form.text("csrf")).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let key_path_typed = form.text("key_path").unwrap_or_default().trim().to_string();
    let password: Zeroizing<Vec<u8>> = Zeroizing::new(
        form.part("password")
            .map(|p| p.data.to_vec())
            .unwrap_or_default(),
    );
    let upload = form.part("key_file").filter(|p| {
        p.filename.as_deref().is_some_and(|n| !n.trim().is_empty()) || !p.data.is_empty()
    });
    macro_rules! refuse {
        ($m:expr) => {
            return form_page(
                &st,
                &sess,
                &fiscal_number,
                &Typed::default(),
                Some(&format!("Касир {}: {}", inn, $m)),
            )
            .await
        };
    }
    // Exactly one of the two: a file, or a path.
    if upload.is_some() != key_path_typed.is_empty() {
        refuse!("оберіть файл нового ключа або вкажіть шлях до нього — щось одне.");
    }
    let upload_as = match upload {
        None => None,
        Some(p) => {
            let name = match upload_name(p.filename.as_deref().unwrap_or_default()) {
                Ok(n) => n,
                Err(m) => refuse!(m),
            };
            if p.data.len() > MAX_KEY_BYTES
                || prro_crypto::interop::prro::containers::detect_format(&p.data).is_none()
            {
                refuse!("файл не схожий на ключ, який шлюз уміє відкрити (JKS, PFX, ZS2, Key-6).");
            }
            Some((name, p))
        }
    };
    let changing = match begin_change(&st, s).await {
        Ok(c) => c,
        Err(m) => refuse!(m),
    };
    let (key_path, saved) = match upload_as {
        Some((name, p)) => match save_upload(&s.keys_dir, &name, &p.data) {
            Ok(path) => (path.display().to_string(), Some(path)),
            Err(m) => {
                drop(changing);
                refuse!(m);
            }
        },
        None => (key_path_typed, None),
    };
    let staged = cashier_keys::stage_next_key(
        &st.inner.main,
        &st.inner.secure,
        s.loader.as_ref(),
        RenewInput {
            fiscal_number: fiscal_number.clone(),
            operator_id: inn.clone(),
            key_path,
            password,
        },
        now(&st),
        Some(AUDIT_ACTOR),
    )
    .await;
    let staged = match staged {
        Ok(x) => x,
        Err(e) => {
            if let Some(path) = &saved {
                let _ = std::fs::remove_file(path);
            }
            drop(changing);
            refuse!(change_error_text(&e));
        }
    };
    let switched = cashier_keys::switch_if_due(
        &st.inner.main,
        &st.inner.secure,
        s.loader.as_ref(),
        &fiscal_number,
        &inn,
        now(&st),
        page_lease(&st),
        Some(AUDIT_ACTOR),
    )
    .await;
    drop(changing);
    let when = match &switched {
        Ok(SwitchOutcome::Switched { .. }) => {
            "Касир уже працює з новим ключем: шлюз підхопить його за кілька секунд, без \
             перезапуску."
                .to_string()
        }
        Ok(SwitchOutcome::Waiting) => "Касир має відкриту ним зміну: її до кінця підписує \
             старий ключ. Новий стане поточним після її закриття, найпізніше — на відкритті \
             наступної зміни."
            .to_string(),
        Ok(SwitchOutcome::KeyFailed { problem }) => format!(
            "Перейти на новий ключ зараз не вдалося: {}. Працює старий ключ.",
            problem_text(problem)
        ),
        Ok(SwitchOutcome::NothingStaged) | Err(_) => {
            "Новий ключ збережено; шлюз перейде на нього сам.".to_string()
        }
    };
    let body = format!(
        "{}<h1>Новий ключ касира</h1>{}\
         <div class=\"card\"><dl><dt>Новий ключ дійсний</dt><dd>{}</dd></dl><p>{}</p>\
         <p><b>Новий ключ має бути зареєстрований у податковій (форма 5-ПРРО) до першої зміни \
         касира з ним.</b></p></div>",
        html::register_head(&fiscal_number, RegisterTab::Cashiers),
        notice(
            "Ключ відкрито і перевірено: він належить цьому касиру.",
            Tone::Ok
        ),
        key_badge(staged.valid_to, now(&st)),
        esc(&when),
    );
    signed_in_page(&st, &sess, "Новий ключ касира", false, &body).await
}

/// `GET /kasa/:fn/kasyr/:inn/vyluchennia` — the confirmation step.
pub(super) async fn remove_confirm(
    State(st): State<AdminUiState>,
    Path((fiscal_number, inn)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let f = esc(&fiscal_number);
    let i = esc(&inn);
    let body = format!(
        "{head}<h1>Вилучити касира?</h1>\
         <div class=\"card\"><p>Касира з ІПН <span class=\"mono\">{i}</span> буде вилучено з \
         каси {f}: він більше не зможе працювати на ній, його ключ шлюз вивантажить сам за \
         кілька секунд. Запис про касира лишається в історії. Касира з відкритою ним зміною та \
         останнього касира каси не вилучають.</p>\
         <form method=\"post\" action=\"/kasa/{f}/kasyr/{i}/vyluchennia\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <button class=\"danger\" type=\"submit\">Так, вилучити касира</button></form></div>",
        head = html::register_head(&fiscal_number, RegisterTab::Cashiers),
        csrf = esc(&sess.csrf),
    );
    signed_in_page(&st, &sess, "Вилучити касира", false, &body).await
}

/// `POST /kasa/:fn/kasyr/:inn/vyluchennia` — `prro admin remove-operator`.
pub(super) async fn remove_post(
    State(st): State<AdminUiState>,
    Path((fiscal_number, inn)): Path<(String, String)>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<std::collections::HashMap<String, String>>,
) -> Response {
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let changing = match begin_change(&st, s).await {
        Ok(c) => c,
        Err(m) => return form_page(&st, &sess, &fiscal_number, &Typed::default(), Some(&m)).await,
    };
    let result = cashier_keys::remove_cashier(
        &st.inner.main,
        &st.inner.secure,
        &fiscal_number,
        &inn,
        page_lease(&st),
        Some(AUDIT_ACTOR),
    )
    .await;
    drop(changing);
    match result {
        Err(e) => {
            let m = format!("Касир {inn}: {}", change_error_text(&e));
            form_page(&st, &sess, &fiscal_number, &Typed::default(), Some(&m)).await
        }
        Ok(removed) => {
            let primary = removed
                .new_primary
                .map(|p| {
                    format!(
                        "<p>Основним касиром каси тепер є касир з ІПН <span class=\"mono\">{}\
                         </span>.</p>",
                        esc(&p)
                    )
                })
                .unwrap_or_default();
            let body = format!(
                "{}<h1>Касира вилучено</h1>\
                 {}<div class=\"card\">{primary}<p>Шлюз вивантажить його ключ сам за кілька \
                 секунд, без перезапуску (якщо на касі відкрита зміна — після її закриття; \
                 відкрити нову зміну касир уже не зможе).</p></div>",
                html::register_head(&fiscal_number, RegisterTab::Cashiers),
                notice(
                    &format!("Касира вилучено з каси {fiscal_number}."),
                    Tone::Ok
                ),
            );
            signed_in_page(&st, &sess, "Касира вилучено", false, &body).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_names() {
        // Ordinary names that merely START like a Windows device name, or are four
        // characters ending in a digit, are not reserved: only COM1-9 / LPT1-9 (and CON, PRN,
        // AUX, NUL) are.
        for ok in [
            "key.jks",
            "Ключ касира 1.pfx",
            "Key-6.dat",
            "a.b.ZS2",
            "company.jks",
            "lptx.pfx",
            "key1.pfx",
            "com12.jks",
        ] {
            assert_eq!(upload_name(ok).as_deref(), Ok(ok), "{ok}");
        }
        assert_eq!(upload_name(" key.jks ").as_deref(), Ok("key.jks"));
        // At most 128 characters (characters, not bytes).
        let at_limit = format!("{}.jks", "к".repeat(124));
        assert_eq!(upload_name(&at_limit).as_deref(), Ok(at_limit.as_str()));
        assert!(upload_name(&format!("{}.jks", "к".repeat(125))).is_err());
        assert!(upload_name(&format!("{}.jks", "k".repeat(300))).is_err());
        for bad in [
            "",
            "  ",
            "../key.jks",
            "..",
            ".hidden",
            "dir/key.jks",
            "dir\\key.jks",
            "C:key.jks",
            "key.jks.",
            "key.jks .",
            "a\u{0}b",
            "CON.jks",
            "com1.pfx",
            "a|b",
        ] {
            assert!(upload_name(bad).is_err(), "{bad:?}");
        }
    }

    /// The keys folder takes a NEW file only: a missing folder is made, a file already there
    /// is never overwritten (and the operator is told so), and a name that is not one file
    /// directly in the folder is refused here too, whatever `upload_name` let through.
    #[test]
    fn save_upload_writes_only_a_new_file_directly_in_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("keys");
        let saved = save_upload(&dir, "key.jks", b"KEY").expect("saved");
        assert_eq!(saved, std::path::absolute(dir.join("key.jks")).unwrap());
        assert_eq!(std::fs::read(&saved).unwrap(), b"KEY");

        let err = save_upload(&dir, "key.jks", b"OTHER").unwrap_err();
        assert!(
            err.contains("уже є файл «key.jks»") && err.contains("не перезаписує"),
            "{err}"
        );
        assert_eq!(std::fs::read(&saved).unwrap(), b"KEY", "not overwritten");

        // "x.jks/": the parent IS the folder, only the file's name differs — refused all the
        // same; the other two leave the folder.
        for bad in ["x.jks/", "../x.jks", "sub/x.jks"] {
            assert_eq!(
                save_upload(&dir, bad, b"KEY"),
                Err("Назва файлу ключа недопустима.".to_string()),
                "{bad:?}"
            );
        }
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("key.jks")]);
    }

    /// The CA not reached while a cashier is added is no fault of the gateway: nothing for the
    /// problem journal to count. Any other fault of the same kind is.
    #[test]
    fn a_ca_not_reached_is_no_error_line_and_a_fault_of_ours_is() {
        use tracing_subscriber::layer::SubscriberExt;
        let _log = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::telemetry::logs::ErrorCountLayer),
        );
        let counted = |detail: &str| -> usize {
            admin_error_text(&AdminError::Infrastructure(detail.to_string()));
            crate::telemetry::logs::snapshot()
                .iter()
                .filter(|s| s.target == "prro::admin_ui")
                .count()
        };
        assert_eq!(
            counted(
                "the key file carries no certificate and it could not be fetched from the CA: x"
            ),
            0
        );
        assert_eq!(counted("INSERT operators: x"), 1);
    }

    /// A file that cannot be created for another reason is NOT reported as one already
    /// there — the operator would rename a file that is not the problem.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_key_file_that_cannot_be_created_is_not_called_already_there() {
        // 128 Cyrillic letters: a name the page accepts, 256 bytes — longer than a Linux
        // file name may be.
        let name = "к".repeat(128);
        assert_eq!(upload_name(&name).as_deref(), Ok(name.as_str()));
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            save_upload(tmp.path(), &name, b"KEY"),
            Err(
                "Не вдалося зберегти файл ключа в теці ключів — подробиці в журналі служби."
                    .to_string()
            )
        );
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }
}
