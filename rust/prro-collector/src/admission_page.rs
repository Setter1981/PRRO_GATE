//! «Допуск»: the installations that wait, the addresses they came from, the list of clients
//! and the refused installations — with the same actions as `prro-collector installation …` and
//! `prro-collector client …` ([`crate::admission`]). Everything shown of a waiting installation
//! was written by a stranger: every value is escaped.

use std::collections::BTreeMap;

use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;

use crate::admission::{self, Card, ClientState, NotDone};
use crate::state::{AppState, Shared};
use crate::web::{csrf_ok, esc, forbidden, opt, page, seg, server_error, session, table, when};

pub fn routes(base: &str) -> Router<Shared> {
    Router::new()
        .route(&format!("{base}/admission"), get(show))
        .route(
            &format!("{base}/admission/installation/:id"),
            post(installation),
        )
        .route(&format!("{base}/admission/client"), post(client))
}

/// Why an action was not done, in the page's language.
fn words(e: &NotDone) -> String {
    match e {
        NotDone::PrefixTooShort | NotDone::Ambiguous(_) => "потрібен повний id установки".into(),
        NotDone::NoSuchCard => "така установка вже не чекає на допуск".into(),
        NotDone::RefusedBefore => {
            "установці відмовлено раніше: допустити її може лише ключ реєстрації".into()
        }
        NotDone::BadTaxNumber => "це не податковий номер".into(),
        NotDone::BadCount => format!("кількість — від 1 до {}", admission::MAX_COUNT),
        NotDone::BadUntil => "останній день — у вигляді РРРР-ММ-ДД".into(),
        NotDone::NoSuchClient => "такого клієнта у списку немає".into(),
    }
}

async fn show(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match body(&st, &csrf).await {
        Ok(b) => page(&st, "Допуск", Some(&csrf), &b),
        Err(e) => server_error(e),
    }
}

fn card_cells(st: &AppState, c: &Card) -> Vec<String> {
    let regs: Vec<String> = c.registers.iter().map(|r| esc(&r.fiscal_number)).collect();
    let businesses: Vec<String> = c
        .businesses
        .iter()
        .map(|b| format!("{} {}", esc(&b.tax_number), esc(&b.name)))
        .collect();
    let list = |v: Vec<String>| {
        if v.is_empty() {
            "ще не показала".to_string()
        } else {
            v.join("<br>")
        }
    };
    vec![
        format!("<code>{}</code>", esc(&c.install_id)),
        format!("{}<br>{}", opt(&c.version), opt(&c.platform)),
        list(regs),
        list(businesses),
        when(st, &Some(c.first_seen_at.clone())),
        when(st, &Some(c.last_seen_at.clone())),
        c.times_asked.to_string(),
        c.address
            .as_deref()
            .map(esc)
            .unwrap_or_else(|| "невідома".into()),
    ]
}

const CARD_HEAD: [&str; 9] = [
    "Id",
    "Версія",
    "Каси",
    "Підприємства",
    "Вперше",
    "Востаннє",
    "Зверталась, разів",
    "Адреса",
    "",
];

async fn body(st: &AppState, csrf: &str) -> sqlx::Result<String> {
    let base = esc(&st.cfg.base_path);
    let token = format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\">",
        esc(csrf)
    );
    let waiting = admission::cards(&st.pool, "waiting").await?;
    let refused = admission::cards(&st.pool, "refused").await?;
    let clients = admission::clients(&st.pool).await?;
    let today = st.local_day(st.now());

    let mut b = format!(
        "<p>Нова установка без ключа реєстрації чекає тут: про неї відомо лише те, що в таблиці, \
         а свої звіти вона тримає в себе, доки її не допущено. Її допускає список клієнтів нижче або людина.</p>\
         <h2>Чекають на допуск: {} з {}</h2>",
        waiting.len(),
        st.cfg.admission.max_waiting
    );
    let rows: Vec<Vec<String>> = waiting
        .iter()
        .map(|c| {
            let mut row = card_cells(st, c);
            row.push(format!(
                "<form method=\"post\" action=\"{base}/admission/installation/{}\">{token}\
                 <button name=\"action\" value=\"admit\">Допустити</button> \
                 <button name=\"action\" value=\"refuse\">Відмовити назавжди</button></form>",
                seg(&c.install_id)
            ));
            row
        })
        .collect();
    b.push_str(&table(&CARD_HEAD, &rows));

    let mut by_address: BTreeMap<String, usize> = BTreeMap::new();
    for c in &waiting {
        *by_address
            .entry(c.address.clone().unwrap_or_else(|| "невідома".into()))
            .or_default() += 1;
    }
    let mut by_address: Vec<(String, usize)> = by_address.into_iter().collect();
    by_address.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    b.push_str("<h2>Чекають — за адресами</h2>");
    b.push_str(&table(
        &["Адреса", "Установок"],
        &by_address
            .iter()
            .map(|(a, n)| vec![esc(a), n.to_string()])
            .collect::<Vec<_>>(),
    ));

    b.push_str("<h2>Список клієнтів</h2>");
    let rows: Vec<Vec<String>> = clients
        .iter()
        .map(|c| {
            vec![
                esc(&c.tax_number),
                esc(&c.label),
                format!("{} з {}", c.left, c.may_admit),
                c.until
                    .as_deref()
                    .map(esc)
                    .unwrap_or_else(|| "без строку".into()),
                match c.state(&today) {
                    ClientState::Open => "<span class=\"b g\">діє</span>".into(),
                    ClientState::Spent => {
                        "<span class=\"b y\">кількість вичерпано — наступний ПК чекатиме</span>"
                            .into()
                    }
                    ClientState::Over => {
                        "<span class=\"b y\">строк минув — наступний ПК чекатиме</span>".into()
                    }
                },
                format!(
                    "<form method=\"post\" action=\"{base}/admission/client\">{token}\
                     <input type=\"hidden\" name=\"tax_number\" value=\"{}\">\
                     <button name=\"action\" value=\"remove\">Прибрати</button></form>",
                    esc(&c.tax_number)
                ),
            ]
        })
        .collect();
    b.push_str(&table(
        &[
            "Податковий номер",
            "Назва",
            "Ще допустить",
            "Останній день",
            "Стан",
            "",
        ],
        &rows,
    ));
    b.push_str(&format!(
        "<form method=\"post\" action=\"{base}/admission/client\">{token}\
         <label>Податковий номер <input name=\"tax_number\" size=\"14\"></label> \
         <label>Назва <input name=\"label\"></label> \
         <label>Скільки ПК <input name=\"count\" size=\"4\" value=\"1\"></label> \
         <label>Останній день (РРРР-ММ-ДД, можна порожнім) <input name=\"until\" size=\"10\"></label> \
         <button name=\"action\" value=\"add\">Додати або задати заново</button></form>"
    ));

    b.push_str(&format!(
        "<h2>Відмовлено: {}</h2><p>Допустити таку установку може лише ключ реєстрації.</p>",
        refused.len()
    ));
    let rows: Vec<Vec<String>> = refused
        .iter()
        .map(|c| {
            let mut row = card_cells(st, c);
            row.push(format!("відмовлено {}", when(st, &c.refused_at)));
            row
        })
        .collect();
    b.push_str(&table(&CARD_HEAD, &rows));
    Ok(b)
}

/// Back to the page, or why the action was not done.
fn done<T>(st: &AppState, csrf: &str, r: sqlx::Result<Result<T, NotDone>>) -> Response {
    match r {
        Ok(Ok(_)) => Redirect::to(&format!("{}/admission", st.cfg.base_path)).into_response(),
        Ok(Err(e)) => {
            let mut r = page(
                st,
                "Допуск",
                Some(csrf),
                &format!(
                    "<p class=\"err\">Не зроблено: {}.</p><p><a href=\"{}/admission\">Назад</a></p>",
                    esc(&words(&e)),
                    esc(&st.cfg.base_path)
                ),
            );
            *r.status_mut() = StatusCode::BAD_REQUEST;
            r
        }
        Err(e) => server_error(e),
    }
}

#[derive(Deserialize)]
struct InstallationForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    action: String,
}

async fn installation(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<InstallationForm>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !csrf_ok(&csrf, &f.csrf) {
        return forbidden();
    }
    let _w = st.write_lock.lock().await;
    let r = match f.action.as_str() {
        "admit" => admission::admit(&st.pool, &st.cfg.silence, &id).await,
        "refuse" => admission::refuse(&st.pool, &id, st.now()).await,
        _ => return (StatusCode::BAD_REQUEST, "немає такої дії").into_response(),
    };
    done(&st, &csrf, r)
}

#[derive(Deserialize)]
struct ClientForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    tax_number: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    count: String,
    #[serde(default)]
    until: String,
}

async fn client(
    State(st): State<Shared>,
    headers: HeaderMap,
    Form(f): Form<ClientForm>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !csrf_ok(&csrf, &f.csrf) {
        return forbidden();
    }
    let _w = st.write_lock.lock().await;
    let r = match f.action.as_str() {
        "add" => {
            admission::client_add(
                &st.pool,
                &f.tax_number,
                &f.label,
                // Not a number: 0, which no entry takes.
                f.count.trim().parse().unwrap_or(0),
                Some(&f.until),
                st.now(),
            )
            .await
        }
        "remove" => admission::client_remove(&st.pool, &f.tax_number).await,
        _ => return (StatusCode::BAD_REQUEST, "немає такої дії").into_response(),
    };
    done(&st, &csrf, r)
}
