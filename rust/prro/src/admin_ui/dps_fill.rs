//! "Заповнити з ДПС" on "Нова каса" (K6, bd PRRO_GATE-5v4) — the tax service's way of adding
//! a register: choose a key, see the registers that key may work with, pick one.
//!
//! The key is one the gateway already knows — a registered cashier's (the common case: one
//! owner's key serves several registers); it is chosen by the cashier's row, and its file,
//! path and password are never put on a page. The gateway asks `Objects` with it (read-only,
//! signed by that key, loaded the way the service loads a cashier's key) at the PRODUCTION
//! command API (`[supervisor.dps] command_url`). A key registered on test registers only is a
//! demo key: the demo server has no command API, so it is told so and nothing is sent.
//!
//! A pick asks again (the list is never trusted back from the browser) and only FILLS the
//! form; the register is added by "Додати касу" — the slice-C function (`add_fn_by`) with its
//! checks and audit row. The tax service's test flag must agree with the mode chosen for the
//! register: a production register flagged testing, or a test one not flagged, is refused in
//! words — never quietly switched. When `Objects` does not carry the flag, the register's own
//! state (`TransactionsRegistrarState.Testing`) is asked.
//!
//! Nothing here writes anything (no lock is taken); the network I/O is never inside a
//! transaction.

use std::collections::HashMap;
use std::path::Path;

use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::Response;

use super::glossary::Tone;
use super::html::esc;
use super::security::Session;
use super::settings::{new_register_page, notice, post_guard, Prefill};
use super::{AdminSettings, AdminUiState};
use crate::db::models::enums::FiscalMode;
use crate::db::repositories::{fiscal_number_config, operators};
use crate::runtime::coding::Coding;
use crate::transports::dps_cmd::{
    CmdOutcome, CommandApiAccess, CommandClientSettings, DpsCommandClient, HttpDpsCommandClient,
    NOT_SUPPORTED_IN_DEMO,
};

type FormMap = Form<HashMap<String, String>>;

/// A cashier's key the gateway knows — one per key file, however many registers it is
/// registered on.
pub(super) struct KnownKey {
    /// The first cashier row with this key: what the form sends.
    pub id: i64,
    /// The cashier's name (of that row).
    pub name: String,
    /// The registers it is registered on.
    pub registers: Vec<String>,
    operator_id: String,
    key_path: String,
    key_pass_enc: Vec<u8>,
}

/// Every active cashier's key, oldest first.
pub(super) async fn known_keys(
    secure: &sqlx::SqlitePool,
) -> Result<Vec<KnownKey>, operators::OperatorsRepoError> {
    let mut by_file: Vec<KnownKey> = Vec::new();
    let mut rows = operators::list_all(secure).await?;
    rows.retain(|r| r.is_active);
    rows.sort_by_key(|r| r.id);
    for row in rows {
        match by_file.iter_mut().find(|k| k.key_path == row.key_path) {
            Some(known) => {
                if !known.registers.contains(&row.fiscal_number) {
                    known.registers.push(row.fiscal_number);
                }
            }
            None => by_file.push(KnownKey {
                id: row.id,
                name: row.name,
                registers: vec![row.fiscal_number],
                operator_id: row.operator_id,
                key_path: row.key_path,
                key_pass_enc: row.key_pass_enc,
            }),
        }
    }
    Ok(by_file)
}

/// The "Заповнити з ДПС" card: a known key and the register's mode.
pub(super) fn card(sess: &Session, keys: &[KnownKey]) -> String {
    let mut out = String::from("<h2>Заповнити з ДПС</h2><div class=\"card\">");
    if keys.is_empty() {
        out.push_str(
            "<p>У шлюзі ще немає касира з ключем, тож запитати ДПС нема чим — заповніть \
             форму нижче вручну.</p></div>",
        );
        return out;
    }
    let options: String = keys
        .iter()
        .map(|k| {
            format!(
                "<option value=\"{}\">{} — каси {}</option>",
                k.id,
                esc(&k.name),
                esc(&k.registers.join(", "))
            )
        })
        .collect();
    out.push_str(&format!(
        "<form method=\"post\" action=\"/nova-kasa/z-dps\" class=\"row-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <div><label for=\"dkey\">Ключ касира</label>\
         <select id=\"dkey\" name=\"key\" required>{options}</select></div>\
         <fieldset><legend>Режим каси</legend>\
         <label><input type=\"radio\" name=\"fiscal_mode\" value=\"test\" required> тестова</label>\
         <label><input type=\"radio\" name=\"fiscal_mode\" value=\"prod\"> бойова</label>\
         </fieldset>\
         <div><button type=\"submit\">Показати каси цього ключа</button></div></form>\
         <p class=\"small\">Шлюз запитає в ДПС (лише читання), з якими касами може працювати \
         ключ, і заповнить форму обраною касою; додасте її ви. Демо-сервер ДПС такого запиту не \
         підтримує — для ключа тестових кас заповніть форму вручну.</p></div>",
        esc(&sess.csrf)
    ));
    out
}

/// One register of the key, as the tax service listed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpsRegister {
    pub fiscal_number: String,
    pub name: Option<String>,
    pub closed: bool,
    /// The tax service's test flag, when `Objects` carried it.
    pub testing: Option<bool>,
    pub tax_number: Option<String>,
    pub vat_payer_inn: Option<String>,
    pub org_name: Option<String>,
    pub point_name: Option<String>,
    pub address: Option<String>,
}

/// The registers of an `Objects` answer, each with its place of business.
pub fn registers_of(answer: &crate::transports::dps_cmd::ObjectsAnswer) -> Vec<DpsRegister> {
    let mut out = Vec::new();
    for object in answer.tax_objects.iter().flatten() {
        for register in object.transactions_registrars.iter().flatten() {
            let Some(fiscal_number) = register.num_fiscal.as_deref().map(str::trim) else {
                continue;
            };
            out.push(DpsRegister {
                fiscal_number: fiscal_number.to_string(),
                name: register.name.clone(),
                closed: register.closed == Some(true),
                testing: register.testing,
                tax_number: object.tin.clone(),
                vat_payer_inn: object.ipn.clone(),
                org_name: object.org_name.clone(),
                point_name: object.name.clone(),
                address: object.address.clone(),
            });
        }
    }
    out
}

/// THE rule: the tax service's test flag agrees with the mode chosen for the register.
pub fn testing_agrees(mode: FiscalMode, testing: bool) -> bool {
    testing == (mode == FiscalMode::Test)
}

fn mode_of(form: &HashMap<String, String>) -> Result<FiscalMode, String> {
    match form.get("fiscal_mode").map(|m| m.trim()) {
        Some("test") => Ok(FiscalMode::Test),
        Some("prod") => Ok(FiscalMode::Prod),
        _ => Err("Оберіть режим каси: тестова або бойова.".to_string()),
    }
}

fn mode_word(mode: FiscalMode) -> &'static str {
    match mode {
        FiscalMode::Test => "тестова",
        FiscalMode::Prod => "бойова",
    }
}

/// The client that asks the production command API with the chosen key — or, in words, why
/// nothing is asked: an unknown key, a demo key (nothing is sent, the key is not even
/// opened), no command API address, a key that does not open.
async fn client_for_key(
    st: &AdminUiState,
    s: &AdminSettings,
    form: &HashMap<String, String>,
) -> Result<(Box<dyn DpsCommandClient>, KnownKey), String> {
    let stale = "Такого ключа в шлюзі немає — оновіть сторінку.".to_string();
    let id: i64 = form
        .get("key")
        .and_then(|k| k.trim().parse().ok())
        .ok_or_else(|| stale.clone())?;
    let keys = known_keys(&st.inner.secure).await.map_err(|e| {
        tracing::error!(target: "prro::admin_ui", error = %e, "operators");
        "Не вдалося прочитати касирів — подробиці в журналі служби.".to_string()
    })?;
    let key = keys.into_iter().find(|k| k.id == id).ok_or(stale)?;

    // The demo rule over the registers the key serves: production if any of them is.
    let registers: Vec<(String, FiscalMode)> = fiscal_number_config::list_all(&st.inner.main)
        .await
        .map_err(|e| {
            tracing::error!(target: "prro::admin_ui", error = %e, "fiscal_number_config");
            "Не вдалося прочитати каси — подробиці в журналі служби.".to_string()
        })?
        .into_iter()
        .map(|r| (r.fiscal_number, r.fiscal_mode))
        .collect();
    let production = key.registers.iter().any(|f| {
        matches!(
            crate::admin::register_command_access(&s.config.supervisor, &registers, f),
            Ok(CommandApiAccess::Production)
        )
    });
    if !production {
        return Err(format!(
            "Ключ «{}» — ключ тестових кас: {NOT_SUPPORTED_IN_DEMO}. Заповніть форму вручну.",
            key.name
        ));
    }
    let Some(url) = s.config.supervisor.dps_command_url() else {
        return Err(
            "Адресу командного API ДПС не задано (prro.toml, [supervisor.dps] \
                    command_url) — заповніть форму вручну."
                .to_string(),
        );
    };

    // The key, loaded the way the service loads a cashier's: the password goes from its
    // stored form straight to the loader and is wiped after.
    let password = Coding::decode(&key.key_pass_enc).map_err(|_| {
        format!(
            "Ключ касира «{}» не відкрився — подробиці в журналі служби.",
            key.name
        )
    })?;
    let ctx = s
        .loader
        .load(&key.operator_id, Path::new(&key.key_path), &password)
        .await
        .map_err(|e| {
            tracing::warn!(
                target: "prro::admin_ui",
                operators_row_id = key.id,
                reason = e.reason(),
                "the chosen cashier's key did not open"
            );
            format!(
                "Ключ касира «{}» не відкрився — подробиці в журналі служби.",
                key.name
            )
        })?;
    drop(password);
    let client = HttpDpsCommandClient::new(
        CommandClientSettings::new(url),
        CommandApiAccess::Production,
        ctx.session,
    );
    Ok((Box::new(client), key))
}

/// An outcome other than an answer, in words. The details (they may name the address) stay
/// in the log.
fn not_answered<T>(outcome: &CmdOutcome<T>) -> String {
    tracing::warn!(
        target: "prro::admin_ui",
        outcome = %outcome.describe().unwrap_or_default(),
        "the tax service's command API did not answer the admin page"
    );
    match outcome {
        CmdOutcome::NotSupportedInDemo => format!("{NOT_SUPPORTED_IN_DEMO}."),
        CmdOutcome::NotFound => "ДПС не знайшла жодної каси для цього ключа.".to_string(),
        CmdOutcome::NotRegistered(text) => format!("ДПС відповіла: {text}"),
        CmdOutcome::Http { status, .. } => {
            format!("ДПС відповіла помилкою (HTTP {status}). Спробуйте пізніше.")
        }
        CmdOutcome::Transport(_) => "Не вдалося запитати ДПС: немає зв'язку з її командним \
                                     API. Спробуйте пізніше або заповніть форму вручну."
            .to_string(),
        CmdOutcome::Decode(_) | CmdOutcome::Ok(_) => {
            "Відповідь ДПС не вдалося прочитати — подробиці в журналі служби.".to_string()
        }
    }
}

async fn ask_registers(client: &dyn DpsCommandClient) -> Result<Vec<DpsRegister>, String> {
    match client.objects().await {
        CmdOutcome::Ok(answer) => Ok(registers_of(&answer)),
        other => Err(not_answered(&other)),
    }
}

/// The key's registers as a table, each with a "pick" button.
fn register_table(
    sess: &Session,
    key: &KnownKey,
    mode: FiscalMode,
    list: &[DpsRegister],
    in_gateway: &[String],
) -> String {
    let mut out = format!("<h2>Каси ключа «{}» у ДПС</h2>", esc(&key.name));
    if list.is_empty() {
        out.push_str(
            "<div class=\"card\"><p>ДПС не назвала жодної каси для цього ключа.</p></div>",
        );
        return out;
    }
    out.push_str(
        "<div class=\"table-wrap\"><table><thead><tr><th>Фіскальний номер</th><th>Каса</th>\
         <th>Точка, адреса</th><th>Податковий номер</th><th>Режим у ДПС</th><th></th></tr>\
         </thead><tbody>",
    );
    for r in list {
        let opt = |v: &Option<String>| esc(v.as_deref().unwrap_or(""));
        let action = if r.closed {
            "закрита".to_string()
        } else if in_gateway.contains(&r.fiscal_number) {
            "уже в шлюзі".to_string()
        } else {
            format!(
                "<form method=\"post\" action=\"/nova-kasa/z-dps/obraty\">\
                 <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
                 <input type=\"hidden\" name=\"key\" value=\"{}\">\
                 <input type=\"hidden\" name=\"fiscal_mode\" value=\"{}\">\
                 <input type=\"hidden\" name=\"fn\" value=\"{}\">\
                 <button type=\"submit\">Обрати</button></form>",
                esc(&sess.csrf),
                key.id,
                match mode {
                    FiscalMode::Test => "test",
                    FiscalMode::Prod => "prod",
                },
                esc(&r.fiscal_number)
            )
        };
        out.push_str(&format!(
            "<tr><td class=\"num\">{}</td><td>{}</td><td>{}<div class=\"small\">{}</div></td>\
             <td>{}</td><td>{}</td><td>{action}</td></tr>",
            esc(&r.fiscal_number),
            opt(&r.name),
            opt(&r.point_name),
            opt(&r.address),
            opt(&r.tax_number),
            match r.testing {
                Some(true) => "тестова",
                Some(false) => "бойова",
                None => "перевіримо при виборі",
            },
        ));
    }
    out.push_str(&format!(
        "</tbody></table></div><p class=\"small\">Обрано режим «{}»: каса, режим якої в ДПС \
         інший, не буде заповнена.</p>",
        mode_word(mode)
    ));
    out
}

/// `POST /nova-kasa/z-dps` — the registers the chosen key may work with.
pub(super) async fn list_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let outcome: Result<String, String> = async {
        let mode = mode_of(&form)?;
        let (client, key) = client_for_key(&st, s, &form).await?;
        let list = ask_registers(client.as_ref()).await?;
        let in_gateway: Vec<String> = fiscal_number_config::list_all(&st.inner.main)
            .await
            .map(|rows| rows.into_iter().map(|r| r.fiscal_number).collect())
            .unwrap_or_default();
        Ok(register_table(&sess, &key, mode, &list, &in_gateway))
    }
    .await;
    match outcome {
        Ok(table) => new_register_page(&st, &sess, &table, &Prefill::default(), true).await,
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

/// `POST /nova-kasa/z-dps/obraty` — fill the form with one of the key's registers, when the
/// tax service's test flag agrees with the chosen mode.
pub(super) async fn pick_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let outcome: Result<Prefill, String> = async {
        let mode = mode_of(&form)?;
        let fiscal_number = form
            .get("fn")
            .map(|f| f.trim().to_string())
            .unwrap_or_default();
        let (client, _key) = client_for_key(&st, s, &form).await?;
        // Asked again: what the browser sends back is not the tax service's word.
        let list = ask_registers(client.as_ref()).await?;
        let register = list
            .into_iter()
            .find(|r| r.fiscal_number == fiscal_number)
            .ok_or_else(|| format!("Каси {fiscal_number} немає серед кас цього ключа в ДПС."))?;
        if register.closed {
            return Err(format!("Каса {fiscal_number} у ДПС закрита."));
        }
        let testing = match register.testing {
            Some(t) => t,
            None => {
                let unknown = format!(
                    "ДПС не повідомила, чи каса {fiscal_number} тестова, — заповніть форму \
                     вручну або спробуйте пізніше."
                );
                let num: u64 = fiscal_number.parse().map_err(|_| unknown.clone())?;
                match client.registrar_state(num, None, None).await {
                    CmdOutcome::Ok(state) => state.testing.ok_or(unknown)?,
                    other => {
                        not_answered(&other);
                        return Err(unknown);
                    }
                }
            }
        };
        if !testing_agrees(mode, testing) {
            return Err(if testing {
                format!(
                    "Каса {fiscal_number} у ДПС зареєстрована як тестова, а обрано режим \
                     «бойова». Оберіть «тестова» або перевірте реєстрацію каси в ДПС."
                )
            } else {
                format!(
                    "Каса {fiscal_number} у ДПС бойова, а обрано режим «тестова». Оберіть \
                     «бойова» або перевірте реєстрацію каси в ДПС."
                )
            });
        }
        Ok(Prefill {
            fiscal_number: register.fiscal_number,
            tax_number: register.tax_number.unwrap_or_default(),
            mode: Some(mode),
            vat_payer_inn: register.vat_payer_inn.unwrap_or_default(),
            org_name: register.org_name.unwrap_or_default(),
            point_name: register.point_name.unwrap_or_default(),
            org_address: register.address.unwrap_or_default(),
        })
    }
    .await;
    match outcome {
        Ok(prefill) => {
            let top = notice(
                &format!(
                    "Поля заповнено з ДПС (каса {}, {}). Перевірте їх і натисніть «Додати касу».",
                    prefill.fiscal_number,
                    prefill.mode.map(mode_word).unwrap_or_default()
                ),
                Tone::Ok,
            );
            new_register_page(&st, &sess, &top, &prefill, true).await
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
