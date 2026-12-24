//! The pages (server-rendered HTML, Ukrainian): one password, sessions in memory, a lock-out on
//! repeated failures, a CSRF token on every POST, and every value escaped (plus a CSP that
//! forbids scripts altogether, as a second wall).

use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use chrono::Duration;
use serde::Deserialize;
use sha2::Sha256;
use sqlx::sqlite::SqliteRow;
use sqlx::Row;

use crate::limits::{client_ip, ip_allowed};
use crate::state::{AppState, Session, Shared};
use crate::store::{set_problem_status, tz_of, STATUSES};
use crate::util::{ct_eq, parse_ts, random_hex};

pub const COOKIE: &str = "prro_collector_session";

/// The pages under `base` (`""` or `/collector`).
pub fn routes(base: &str) -> Router<Shared> {
    let p = |path: &str| format!("{base}{path}");
    let r = Router::new()
        .route(&p("/"), get(overview))
        .route(
            &p("/install/:id"),
            get(installation).post(installation_save),
        )
        .route(&p("/install/:id/pace"), post(pace_save))
        .route(&p("/install/:id/channel"), post(channel_save))
        .route(&p("/install/:id/offline"), post(offline_save))
        .route(&p("/problems"), get(problems))
        .route(&p("/problem/:fp"), get(problem).post(problem_save))
        .route(&p("/crashes"), get(crashes))
        .route(&p("/versions"), get(versions))
        .route(&p("/alerts"), get(alerts_page))
        .route(&p("/search"), get(search))
        .route(&p("/login"), get(login_page).post(login))
        .route(&p("/logout"), post(logout))
        .merge(crate::admission_page::routes(base));
    if base.is_empty() {
        r
    } else {
        r.route(base, get(overview))
    }
}

// ---------------------------------------------------------------- password

/// `pbkdf2-sha256$<iterations>$<salt hex>$<hash hex>`.
pub fn hash_password(password: &str, iterations: u32) -> String {
    let salt = random_hex(16);
    let salt = hex::decode(salt).expect("hex");
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut out);
    format!(
        "pbkdf2-sha256${iterations}${}${}",
        hex::encode(salt),
        hex::encode(out)
    )
}

pub fn verify_password(stored: &str, password: &str) -> bool {
    let parts: Vec<&str> = stored.trim().split('$').collect();
    let [scheme, iterations, salt, expected] = parts.as_slice() else {
        return false;
    };
    let (Ok(iterations), Ok(salt), Ok(expected)) = (
        iterations.parse::<u32>(),
        hex::decode(salt),
        hex::decode(expected),
    ) else {
        return false;
    };
    if *scheme != "pbkdf2-sha256" || iterations == 0 || expected.is_empty() || expected.len() > 64 {
        return false;
    }
    let mut out = vec![0u8; expected.len()];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut out);
    ct_eq(&out, &expected)
}

// ---------------------------------------------------------------- html

/// Escape for text and attribute values.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            _ => o.push(c),
        }
    }
    o
}

pub(crate) fn opt(s: &Option<String>) -> String {
    s.as_deref().map(esc).unwrap_or_else(|| "—".into())
}

/// A stored UTC time shown in the configured zone.
pub(crate) fn when(st: &AppState, s: &Option<String>) -> String {
    match s.as_deref().and_then(parse_ts) {
        Some(t) => t
            .with_timezone(&tz_of(&st.cfg.alerts.time_zone))
            .format("%d.%m.%Y %H:%M")
            .to_string(),
        None => opt(s),
    }
}

pub(crate) fn badge(health: &str) -> String {
    let (class, text) = match health {
        "green" => ("g", "добре"),
        "yellow" => ("y", "увага"),
        "red" => ("r", "погано"),
        crate::health::UNUSED => ("n", "не використовувалась"),
        _ => ("n", "невідомо"),
    };
    format!("<span class=\"b {class}\">{text}</span>")
}

/// Cells are HTML already (escaped by the caller).
pub(crate) fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    if rows.is_empty() {
        return "<p class=\"m\">немає даних</p>".into();
    }
    let mut o = String::from("<table><tr>");
    for h in head {
        o.push_str(&format!("<th>{}</th>", esc(h)));
    }
    o.push_str("</tr>");
    for r in rows {
        o.push_str("<tr>");
        for c in r {
            o.push_str(&format!("<td>{c}</td>"));
        }
        o.push_str("</tr>");
    }
    o.push_str("</table>");
    o
}

pub(crate) fn link(st: &AppState, path: &str, text: &str) -> String {
    format!(
        "<a href=\"{}{}\">{}</a>",
        esc(&st.cfg.base_path),
        esc(path),
        esc(text)
    )
}

/// Path segments carry ids and fingerprints only; percent-encode anything else.
pub(crate) fn seg(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

const STYLE: &str = "body{font:14px/1.4 system-ui,sans-serif;margin:0;color:#222;background:#fafafa}\
header{background:#234;color:#fff;padding:8px 16px;display:flex;gap:16px;flex-wrap:wrap;align-items:center}\
header a{color:#fff}main{padding:16px;max-width:1300px}table{border-collapse:collapse;margin:8px 0;background:#fff}\
td,th{border:1px solid #ccc;padding:3px 6px;text-align:left;vertical-align:top}th{background:#eee}\
.b{padding:1px 6px;border-radius:8px;font-size:12px}.g{background:#cfc}.y{background:#ffc}.r{background:#fcc}.n{background:#ddd}\
.m{color:#777}pre{white-space:pre-wrap;word-break:break-all;background:#fff;border:1px solid #ccc;padding:6px;max-height:400px;overflow:auto}\
form.i{display:inline}input,select,textarea{font:inherit}.err{color:#a00}";

pub(crate) fn page(st: &AppState, title: &str, csrf: Option<&str>, body: &str) -> Response {
    let b = esc(&st.cfg.base_path);
    let nav = match csrf {
        Some(token) => format!(
            "<a href=\"{b}/\">Огляд</a><a href=\"{b}/problems\">Проблеми</a>\
             <a href=\"{b}/crashes\">Падіння</a><a href=\"{b}/versions\">Версії</a>\
             <a href=\"{b}/alerts\">Сповіщення</a><a href=\"{b}/admission\">Допуск</a>\
             <form class=\"i\" method=\"get\" action=\"{b}/search\"><input name=\"q\" placeholder=\"ФН або id установки\"></form>\
             <form class=\"i\" method=\"post\" action=\"{b}/logout\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">\
             <button>Вийти</button></form>",
            esc(token)
        ),
        None => String::new(),
    };
    let html = format!(
        "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{} — колектор ПРРО</title><style>{STYLE}</style></head><body>\
         <header><b>Колектор ПРРО</b>{nav}</header><main><h1>{}</h1>{body}</main></body></html>",
        esc(title),
        esc(title)
    );
    let mut resp = ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub(crate) fn server_error(e: impl std::fmt::Display) -> Response {
    tracing::error!(error = %e, "page failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "помилка").into_response()
}

// ---------------------------------------------------------------- sessions

fn cookie_value(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
}

/// The session's CSRF token, or a redirect to the login page.
pub(crate) fn session(st: &AppState, headers: &HeaderMap) -> Result<String, Box<Response>> {
    let now = st.now();
    let token = cookie_value(headers);
    let mut sessions = st.sessions.lock().unwrap();
    sessions.retain(|_, s| s.expires > now);
    match token.and_then(|t| sessions.get(&t)) {
        Some(s) => Ok(s.csrf.clone()),
        None => Err(Box::new(
            Redirect::to(&format!("{}/login", st.cfg.base_path)).into_response(),
        )),
    }
}

pub(crate) fn csrf_ok(expected: &str, got: &str) -> bool {
    ct_eq(expected.as_bytes(), got.as_bytes())
}

pub(crate) fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, "CSRF").into_response()
}

fn login_form(st: &AppState, message: Option<&str>) -> String {
    let msg = message
        .map(|m| format!("<p class=\"err\">{}</p>", esc(m)))
        .unwrap_or_default();
    let disabled = if st.cfg.ui.password_hash.is_none() {
        "<p class=\"err\">Вхід вимкнено: у конфігурації немає ui.password_hash.</p>"
    } else {
        ""
    };
    format!(
        "{disabled}{msg}<form method=\"post\" action=\"{}/login\">\
         <label>Пароль <input type=\"password\" name=\"password\" autofocus></label> \
         <button>Увійти</button></form>",
        esc(&st.cfg.base_path)
    )
}

async fn login_page(State(st): State<Shared>) -> Response {
    page(&st, "Вхід", None, &login_form(&st, None))
}

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    password: String,
}

fn locked(st: &AppState, key: Option<std::net::IpAddr>) -> bool {
    let now = st.now();
    st.logins
        .lock()
        .unwrap()
        .get(&key)
        .and_then(|f| f.locked_until)
        .is_some_and(|until| until > now)
}

/// Count a failure for this address and for everyone (the global threshold is 4×).
fn failed(st: &AppState, ip: Option<std::net::IpAddr>) {
    let now = st.now();
    let ui = &st.cfg.ui;
    let window = Duration::minutes(ui.lockout_minutes);
    let mut logins = st.logins.lock().unwrap();
    for (key, limit) in [(ip, ui.lockout_failures), (None, ui.lockout_failures * 4)] {
        let f = logins.entry(key).or_default();
        if f.first_at.is_none_or(|t| now - t > window) {
            f.count = 0;
            f.first_at = Some(now);
        }
        f.count += 1;
        if f.count >= limit.max(1) {
            f.locked_until = Some(now + window);
            f.count = 0;
            f.first_at = None;
            tracing::warn!(global = key.is_none(), "login locked out");
        }
        if ip.is_none() {
            break; // unknown address: the global entry is the only one
        }
    }
}

async fn login(
    State(st): State<Shared>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let ip = client_ip(&st, peer.map(|c| c.0), &headers);
    if !ip_allowed(&st, ip) || locked(&st, ip) || locked(&st, None) {
        let mut r = page(
            &st,
            "Вхід",
            None,
            &login_form(&st, Some("Забагато спроб. Спробуйте пізніше.")),
        );
        *r.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        return r;
    }
    let ok = match st.cfg.ui.password_hash.clone() {
        Some(hash) => {
            let pw = form.password;
            tokio::task::spawn_blocking(move || verify_password(&hash, &pw))
                .await
                .unwrap_or(false)
        }
        None => false,
    };
    if !ok {
        failed(&st, ip);
        let mut r = page(
            &st,
            "Вхід",
            None,
            &login_form(&st, Some("Невірний пароль.")),
        );
        *r.status_mut() = StatusCode::UNAUTHORIZED;
        return r;
    }
    st.logins.lock().unwrap().remove(&ip);
    let token = random_hex(32);
    let now = st.now();
    let hours = st.cfg.ui.session_hours.max(1);
    st.sessions.lock().unwrap().insert(
        token.clone(),
        Session {
            csrf: random_hex(16),
            expires: now + Duration::hours(hours),
        },
    );
    let path = if st.cfg.base_path.is_empty() {
        "/"
    } else {
        st.cfg.base_path.as_str()
    };
    let cookie = format!(
        "{COOKIE}={token}; Path={path}; HttpOnly; SameSite=Strict; Max-Age={}{}",
        hours * 3600,
        if st.cfg.ui.cookie_secure {
            "; Secure"
        } else {
            ""
        }
    );
    let mut r = Redirect::to(&format!("{}/", st.cfg.base_path)).into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        r.headers_mut().insert(header::SET_COOKIE, v);
    }
    r
}

#[derive(Deserialize)]
struct CsrfForm {
    #[serde(default)]
    csrf: String,
}

async fn logout(State(st): State<Shared>, headers: HeaderMap, Form(f): Form<CsrfForm>) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !csrf_ok(&csrf, &f.csrf) {
        return forbidden();
    }
    if let Some(t) = cookie_value(&headers) {
        st.sessions.lock().unwrap().remove(&t);
    }
    Redirect::to(&format!("{}/login", st.cfg.base_path)).into_response()
}

// ---------------------------------------------------------------- pages

fn s(row: &SqliteRow, i: usize) -> Option<String> {
    row.try_get::<Option<String>, _>(i).ok().flatten()
}

fn n(row: &SqliteRow, i: usize) -> i64 {
    row.try_get::<Option<i64>, _>(i).ok().flatten().unwrap_or(0)
}

async fn overview(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match crate::overview::body(&st).await {
        Ok(body) => page(&st, "Огляд", Some(&csrf), &body),
        Err(e) => server_error(e),
    }
}

/// The exact build and, under it, the target it was built for (`—` for a gateway that does
/// not name them).
pub(crate) fn build_cell(build: &Option<String>, target: &Option<String>) -> String {
    match target {
        Some(t) => format!("{}<br><span class=\"m\">{}</span>", opt(build), esc(t)),
        None => opt(build),
    }
}

/// One value of the installation's `host_json` (`—` when absent).
fn host_field(host: &Option<String>, key: &str) -> String {
    let v = host
        .as_deref()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
        .and_then(|v| v.get(key).cloned());
    match v {
        Some(serde_json::Value::String(s)) => esc(&s),
        Some(serde_json::Value::Null) | None => "—".into(),
        Some(other) => esc(&other.to_string()),
    }
}

fn json_table(text: &Option<String>) -> String {
    let Some(v) = text
        .as_deref()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
    else {
        return "<p class=\"m\">немає даних</p>".into();
    };
    match v {
        serde_json::Value::Object(map) => {
            let rows: Vec<Vec<String>> = map
                .iter()
                .map(|(k, v)| {
                    let val = match v {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Null => "—".into(),
                        other => other.to_string(),
                    };
                    vec![esc(k), esc(&val)]
                })
                .collect();
            table(&["Поле", "Значення"], &rows)
        }
        other => format!("<pre>{}</pre>", esc(&other.to_string())),
    }
}

async fn installation(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match installation_body(&st, &id, &csrf).await {
        Ok(Some((title, body))) => page(&st, &title, Some(&csrf), &body),
        Ok(None) => (StatusCode::NOT_FOUND, "немає такої установки").into_response(),
        Err(e) => server_error(e),
    }
}

async fn installation_body(
    st: &AppState,
    id: &str,
    csrf: &str,
) -> sqlx::Result<Option<(String, String)>> {
    let Some(i) = sqlx::query(
        "SELECT label, first_seen_at, last_seen_at, current_version, consent_level, health, \
         health_reasons, clock_skew_ms, reports_missing, time_zone, quiet_from, quiet_to, \
         host_json, process_json, last_report_at, current_build, build_target, \
         pulse_clock_skew_ms, latest_report_at, admitted_by \
         FROM installations WHERE install_id = ?",
    )
    .bind(id)
    .fetch_optional(&st.pool)
    .await?
    else {
        return Ok(None);
    };
    let label = s(&i, 0);
    let latest = s(&i, 18);
    let title = format!(
        "ПК {}",
        crate::names::pc_name(label.as_deref(), s(&i, 12).as_deref(), id)
    );
    // A health from a report older than the limit is shown as of that report.
    let as_of = match s(&i, 14).as_deref().and_then(parse_ts) {
        Some(t) if st.now() - t > st.stalled_limit() => {
            format!("станом на {}: ", when(st, &s(&i, 14)))
        }
        Some(_) => String::new(),
        None => "звітів не було: ".into(),
    };
    let mut b = String::new();
    b.push_str(&table(
        &[
            "Id",
            "Вперше",
            "Допущено",
            "Остання активність",
            "Останній звіт",
            "Версія",
            "Збірка",
            "Згода",
            "Стан",
            "Годинник, с",
            "Годинник за пульсом, с",
            "Втрачено звітів",
        ],
        &[vec![
            esc(id),
            when(st, &s(&i, 1)),
            match s(&i, 19).as_deref() {
                Some("list") => "за списком клієнтів",
                Some("hand") => "вручну",
                _ => "ключем",
            }
            .to_string(),
            when(st, &s(&i, 2)),
            when(st, &s(&i, 14)),
            opt(&s(&i, 3)),
            opt(&s(&i, 15)),
            n(&i, 4).to_string(),
            format!(
                "{as_of}{} {}",
                badge(&s(&i, 5).unwrap_or_default()),
                opt(&s(&i, 6))
            ),
            i.try_get::<Option<i64>, _>(7)
                .ok()
                .flatten()
                .map(|v| (v / 1000).to_string())
                .unwrap_or_else(|| "—".into()),
            // PC minus collector, less the pulse's travel time (negative: the PC is behind).
            i.try_get::<Option<i64>, _>(17)
                .ok()
                .flatten()
                .map(|v| (v / 1000).to_string())
                .unwrap_or_else(|| "—".into()),
            n(&i, 8).to_string(),
        ]],
    ));
    b.push_str(&format!(
        "<h2>Налаштування</h2><form method=\"post\" action=\"{}/install/{}\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <label>Назва <input name=\"label\" value=\"{}\"></label> \
         <label>Часовий пояс <input name=\"time_zone\" value=\"{}\"></label> \
         <label>Тиха пора з <input name=\"quiet_from\" size=\"5\" value=\"{}\"></label> \
         <label>до <input name=\"quiet_to\" size=\"5\" value=\"{}\"></label> \
         <button>Зберегти</button></form>",
        esc(&st.cfg.base_path),
        seg(id),
        esc(csrf),
        esc(label.as_deref().unwrap_or("")),
        opt(&s(&i, 9)),
        opt(&s(&i, 10)),
        opt(&s(&i, 11)),
    ));
    b.push_str(&crate::pace::block(st, id, csrf).await?);
    b.push_str(&crate::channel::block(st, id, csrf).await?);
    b.push_str(&crate::forced_offline::block(st, id, csrf).await?);

    let regs = sqlx::query(
        "SELECT r.ordinal, r.fiscal_number, r.mode, r.node_mode, r.shift_state, \
         r.free_offline_codes, r.offline_seconds_this_month, r.held_documents, \
         r.oldest_non_terminal_age_s, r.key_expires_in_days, r.health, r.health_reasons, \
         r.stopped_since, r.updated_at, r.shift_ever_opened, r.tax_number, r.org_name, \
         r.point_name, r.address, c.name, r.shift_opened_at, r.shift_open_s, \
         r.not_final_documents, r.register_key, r.settings_json, r.cashiers \
         FROM registers r LEFT JOIN chains c ON c.tax_number = r.tax_number \
         WHERE r.install_id = ? \
         ORDER BY c.name IS NULL, c.name, r.org_name, r.tax_number, r.point_name, r.address, \
         r.fiscal_number, r.ordinal",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let rows: Vec<Vec<String>> = regs
        .iter()
        .map(|r| {
            let business = s(r, 15).map(|t| {
                let b = crate::names::business_title(s(r, 16).as_deref(), &t);
                match s(r, 19) {
                    Some(chain) => format!("{chain} / {b}"),
                    None => b,
                }
            });
            let shop = crate::names::shop_title(s(r, 17).as_deref(), s(r, 18).as_deref());
            let shift = match (s(r, 20), r.try_get::<Option<i64>, _>(21).ok().flatten()) {
                (Some(o), Some(secs)) => format!(
                    "{} (з {}, {})",
                    opt(&s(r, 4)),
                    when(st, &Some(o)),
                    esc(&crate::reports::duration_words(secs))
                ),
                (Some(o), None) => format!("{} (з {})", opt(&s(r, 4)), when(st, &Some(o))),
                _ => opt(&s(r, 4)),
            };
            // Not in the newest report: not shown with its old state.
            let updated = s(r, 13).unwrap_or_default();
            if latest.as_deref().is_some_and(|l| updated.as_str() < l) {
                let mut row = vec![
                    n(r, 0).to_string(),
                    opt(&s(r, 1)),
                    opt(&business),
                    opt(&shop),
                ];
                row.extend(std::iter::repeat_n("—".to_string(), 10));
                row.push(format!(
                    "<span class=\"b n\">не в останньому звіті</span> (востаннє {})",
                    when(st, &s(r, 13))
                ));
                row.push("—".into());
                row.push(when(st, &s(r, 13)));
                return row;
            }
            vec![
                n(r, 0).to_string(),
                opt(&s(r, 1)),
                opt(&business),
                opt(&shop),
                opt(&s(r, 2)),
                opt(&s(r, 3)),
                shift,
                match r.try_get::<Option<i64>, _>(14).ok().flatten() {
                    Some(0) => "ні".to_string(),
                    Some(_) => "так".to_string(),
                    None => "—".to_string(),
                },
                n(r, 5).to_string(),
                format!("{:.1}", n(r, 6) as f64 / 3600.0),
                n(r, 7).to_string(),
                r.try_get::<Option<i64>, _>(8)
                    .ok()
                    .flatten()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "—".into()),
                // Now, at its report (the day's counts below hold final documents only).
                match r.try_get::<Option<i64>, _>(22).ok().flatten() {
                    Some(0) => "0".to_string(),
                    Some(v) => format!("<span class=\"b y\">{v}</span>"),
                    None => "—".to_string(),
                },
                r.try_get::<Option<i64>, _>(9)
                    .ok()
                    .flatten()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "—".into()),
                format!(
                    "{} {}",
                    badge(&s(r, 10).unwrap_or_default()),
                    opt(&s(r, 11))
                ),
                when(st, &s(r, 12)),
                when(st, &s(r, 13)),
            ]
        })
        .collect();
    b.push_str("<h2>Каси</h2>");
    b.push_str(&table(
        &[
            "№",
            "ФН",
            "Мережа / підприємство",
            "Точка",
            "Режим",
            "Вузол",
            "Зміна",
            "Зміни відкривались",
            "Офлайн-коди",
            "Офлайн, год/міс",
            "Утримано",
            "Без фіналу, с",
            "Не у фінальному стані",
            "Ключ, дн",
            "Стан",
            "Зупинена з",
            "Оновлено",
        ],
        &rows,
    ));

    // How each register is set up, as the newest report says: `—` — not said (an older gateway,
    // or a register no longer in the report), which is not "off".
    let rows: Vec<Vec<String>> = regs
        .iter()
        .map(|r| {
            let current = latest
                .as_deref()
                .is_none_or(|l| s(r, 13).unwrap_or_default().as_str() >= l);
            let set: prro_telemetry_contract::RegisterSettings = s(r, 24)
                .filter(|_| current)
                .and_then(|j| serde_json::from_str(&j).ok())
                .unwrap_or_default();
            let cashiers = r.try_get::<Option<i64>, _>(25).ok().flatten();
            let either = |on: Option<bool>, yes: &str, no: &str| match on {
                Some(true) => yes.to_string(),
                Some(false) => no.to_string(),
                None => "—".to_string(),
            };
            vec![
                esc(&crate::names::register_title(
                    s(r, 17).as_deref(),
                    s(r, 18).as_deref(),
                    s(r, 1).as_deref(),
                    n(r, 0),
                )),
                match cashiers.filter(|_| current) {
                    Some(0) => "<span class=\"b y\">немає касира</span>".into(),
                    Some(many) => many.to_string(),
                    None => "—".into(),
                },
                either(set.excise_allowed, "дозволено", "не дозволено"),
                either(set.excise_whole_units_only, "так", "ні"),
                match set.cash_between_shifts.as_deref() {
                    Some("CARRY") => "переходить до наступної".into(),
                    Some("RESET") => "обнуляється".into(),
                    other => opt(&other.map(str::to_string)),
                },
                either(set.offline_limits_lifted, "знято", "діє"),
                either(set.auto_code_request, "так", "ні"),
            ]
        })
        .collect();
    b.push_str("<h2>Налаштування кас</h2>");
    b.push_str(&table(
        &[
            "Каса",
            "Касирів із ключем",
            "Продаж підакцизних товарів",
            "Лише цілими пляшками",
            "Готівка після закриття зміни",
            "Обмеження часу офлайн",
            "Сам запитує офлайн-коди",
        ],
        &rows,
    ));

    // Each register's day (the shops' day): the documents it ended, from a gateway that
    // names the register (an older one counts for the whole PC only — the overview's figure).
    let today = st.local_day(st.now());
    let day_list = [
        (today.clone(), "сьогодні"),
        (crate::util::day_before(&today).unwrap_or_default(), "учора"),
    ];
    let mut reg_day_rows = Vec::new();
    {
        let mut conn = st.pool.acquire().await?;
        for r in &regs {
            let key = s(r, 23).unwrap_or_default();
            for (d, words) in &day_list {
                let docs = crate::reports::register_day_docs(&mut conn, id, &key, d).await?;
                let codes =
                    crate::reports::register_day_offline_codes(&mut conn, id, &key, d).await?;
                reg_day_rows.push(vec![
                    esc(&crate::names::register_title(
                        s(r, 17).as_deref(),
                        s(r, 18).as_deref(),
                        s(r, 1).as_deref(),
                        n(r, 0),
                    )),
                    format!("{words}, {}", esc(&crate::reports::day_words(d))),
                    esc(&crate::reports::docs_words(&docs)),
                    esc(&crate::reports::offline_codes_words(codes)),
                ]);
            }
        }
    }
    b.push_str("<h2>Каси за день</h2>");
    b.push_str(&table(
        &[
            "Каса",
            "День",
            "Документи у фінальному стані",
            "Офлайн-коди",
        ],
        &reg_day_rows,
    ));

    // Each register's offline sessions, newest first: how long each stage of the outage took.
    let mut offline_rows = Vec::new();
    for r in &regs {
        let title = esc(&crate::names::register_title(
            s(r, 17).as_deref(),
            s(r, 18).as_deref(),
            s(r, 1).as_deref(),
            n(r, 0),
        ));
        let sessions = sqlx::query(
            "SELECT state, opened_at, ended_at, ended_as, link_lost_at, link_detected_at, \
             drain_finished_at, documents_json, drain_interrupts, drain_passes_partial, held, \
             returned_by, operator_go_online_at FROM offline_sessions \
             WHERE install_id = ? AND register_key = ? \
             ORDER BY opened_at IS NULL, opened_at DESC, session DESC LIMIT 20",
        )
        .bind(id)
        .bind(s(r, 23))
        .fetch_all(&st.pool)
        .await?;
        for o in &sessions {
            // From one moment to another; either not known — not known.
            let took = |from: usize, to: usize| -> String {
                match (
                    s(o, from).as_deref().and_then(parse_ts),
                    s(o, to).as_deref().and_then(parse_ts),
                ) {
                    (Some(a), Some(b)) if b >= a => {
                        esc(&crate::reports::stage_words((b - a).num_seconds()))
                    }
                    _ => "—".into(),
                }
            };
            let detected = match s(o, 11).as_deref() {
                Some("operator") => format!("повернув оператор {}", when(st, &s(o, 12))),
                _ => when(st, &s(o, 5)),
            };
            let docs: Vec<(String, String, i64)> = s(o, 7)
                .and_then(|j| {
                    serde_json::from_str::<Vec<prro_telemetry_contract::SessionDocCount>>(&j).ok()
                })
                .unwrap_or_default()
                .into_iter()
                .map(|d| {
                    (
                        d.doc_type,
                        d.state,
                        i64::try_from(d.count).unwrap_or(i64::MAX),
                    )
                })
                .collect();
            offline_rows.push(vec![
                title.clone(),
                when(st, &s(o, 1)),
                if s(o, 3).is_some() {
                    took(1, 2)
                } else {
                    "триває".into()
                },
                when(st, &s(o, 4)),
                detected,
                took(4, 5),
                took(5, 6),
                esc(&crate::reports::docs_words(&docs)),
                format!("{} / {}", n(o, 8), n(o, 9)),
                String::from(if n(o, 10) != 0 { "так" } else { "ні" }),
                esc(crate::reports::offline_session_words(
                    &s(o, 3).or_else(|| s(o, 0)).unwrap_or_default(),
                )),
            ]);
        }
    }
    b.push_str("<h2>Офлайн-сесії</h2>");
    b.push_str(&table(
        &[
            "Каса",
            "Почалась",
            "Тривала",
            "Зв'язок втрачено",
            "Зв'язок знайдено",
            "Без зв'язку",
            "Від знайденого зв'язку до передачі всіх документів",
            "Документи",
            "Передачу перервано / неповних проходів",
            "Утримано документ",
            "Чим закінчилась",
        ],
        &offline_rows,
    ));

    let probs = sqlx::query(
        "SELECT o.fingerprint, p.class, p.source, p.kind, p.code, p.status, SUM(o.count), MAX(o.day) \
         FROM problem_occurrences o JOIN problems p ON p.fingerprint = o.fingerprint \
         WHERE o.install_id = ? GROUP BY o.fingerprint ORDER BY MAX(o.day) DESC LIMIT 50",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let rows: Vec<Vec<String>> = probs
        .iter()
        .map(|r| {
            let fp = s(r, 0).unwrap_or_default();
            vec![
                link(st, &format!("/problem/{}", seg(&fp)), &fp),
                opt(&s(r, 1)),
                format!("{}/{}/{}", opt(&s(r, 2)), opt(&s(r, 3)), opt(&s(r, 4))),
                opt(&s(r, 5)),
                n(r, 6).to_string(),
                opt(&s(r, 7)),
            ]
        })
        .collect();
    let nights = sqlx::query(
        "SELECT night, ordinal, fiscal_number, point_name, address, state, known, opened_at, \
         open_s FROM midnight_shifts WHERE install_id = ? ORDER BY night DESC, ordinal LIMIT 200",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let night_rows: Vec<Vec<String>> = nights
        .iter()
        .map(|r| {
            let known = n(r, 6) != 0;
            vec![
                opt(&s(r, 0)),
                esc(&crate::names::register_title(
                    s(r, 3).as_deref(),
                    s(r, 4).as_deref(),
                    s(r, 2).as_deref(),
                    n(r, 1),
                )),
                if known {
                    opt(&s(r, 5))
                } else {
                    format!("невідомо (ПК мовчав; останній звіт: {})", opt(&s(r, 5)))
                },
                match (s(r, 7), r.try_get::<Option<i64>, _>(8).ok().flatten()) {
                    (Some(o), Some(secs)) => format!(
                        "{} ({} на час звіту)",
                        when(st, &Some(o)),
                        esc(&crate::reports::duration_words(secs))
                    ),
                    (Some(o), None) => when(st, &Some(o)),
                    _ => "—".into(),
                },
            ]
        })
        .collect();
    b.push_str("<h2>Зміни, відкриті о 00:00</h2>");
    b.push_str(&table(&["Ніч", "Каса", "Стан", "Відкрита з"], &night_rows));

    b.push_str("<h2>Проблеми</h2>");
    b.push_str(&table(
        &[
            "Відбиток",
            "Клас",
            "Джерело/вид/код",
            "Статус",
            "Разів",
            "Останній день",
        ],
        &rows,
    ));

    let timeline = sqlx::query(
        "SELECT at, what, detail FROM ( \
           SELECT received_at AS at, 'пульс' AS what, event || ' ' || version AS detail FROM pulse_events WHERE install_id = ? \
           UNION ALL SELECT received_at, 'падіння', location || ' ' || version FROM crash_events WHERE install_id = ? \
           UNION ALL SELECT received_at, 'повідомлення', COALESCE(text, '(текст — лише на рівні 2)') FROM user_reports WHERE install_id = ? \
           UNION ALL SELECT created_at, 'сповіщення', text FROM alerts_log WHERE instr(dedup_key, ?) > 0 \
           UNION ALL SELECT received_at, 'номери звітів пішли назад', \
             'з ' || from_seq || ' на ' || to_seq || ' — базу шлюзу відновлено з копії?' \
             FROM report_seq_resets WHERE install_id = ? \
         ) ORDER BY at DESC LIMIT 100",
    )
    .bind(id)
    .bind(id)
    .bind(id)
    .bind(id)
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let rows: Vec<Vec<String>> = timeline
        .iter()
        .map(|r| vec![when(st, &s(r, 0)), opt(&s(r, 1)), opt(&s(r, 2))])
        .collect();
    b.push_str("<h2>Хронологія</h2>");
    b.push_str(&table(&["Коли", "Що", "Деталі"], &rows));

    // The comparison with the reference program, today and yesterday (the overview's figures).
    let today = st.local_day(st.now());
    let mut cmp_rows = Vec::new();
    {
        let mut conn = st.pool.acquire().await?;
        for (d, words) in [
            (today.clone(), "сьогодні"),
            (crate::util::day_before(&today).unwrap_or_default(), "учора"),
        ] {
            let days = crate::reports::companion_day(&mut conn, id, &d).await?;
            let k = crate::reports::comparison(&days);
            if k == crate::reports::Comparison::default() {
                continue;
            }
            let mut row = vec![format!("{words}, {}", esc(&crate::reports::day_words(&d)))];
            row.extend(crate::overview::comparison_cells(&k));
            cmp_rows.push(row);
        }
    }
    b.push_str("<h2>Порівняння з еталонною програмою</h2>");
    b.push_str(&table(
        &[
            "День",
            "Збіглося",
            "Розбіжностей",
            "Не віддзеркалено",
            "Зміни: однакові / різні / не порівняно",
            "Передано викликів",
            "Негаразди супутніх",
        ],
        &cmp_rows,
    ));

    let comps = sqlx::query(
        "SELECT component, version, state, updated_at, rss_bytes, counters_json, \
         last_errors_json, received_at FROM companions WHERE install_id = ? ORDER BY component",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let rows: Vec<Vec<String>> = comps
        .iter()
        .map(|r| {
            let component = s(r, 0).unwrap_or_default();
            let received = s(r, 7).unwrap_or_default();
            let state = if latest.as_deref().is_some_and(|l| received.as_str() < l) {
                format!(
                    "<span class=\"b n\">не в останньому звіті</span> (востаннє {})",
                    when(st, &s(r, 7))
                )
            } else {
                esc(crate::reports::companion_state_words(
                    &component,
                    &s(r, 2).unwrap_or_default(),
                ))
            };
            vec![
                esc(&component),
                opt(&s(r, 1)),
                state,
                when(st, &s(r, 3)),
                (n(r, 4) >> 20).to_string(),
                format!("<pre>{}</pre>", opt(&s(r, 5))),
                format!("<pre>{}</pre>", opt(&s(r, 6))),
            ]
        })
        .collect();
    b.push_str("<h2>Супутні сервіси</h2>");
    b.push_str(&table(
        &[
            "Сервіс",
            "Версія",
            "Стан",
            "Оновлено",
            "Пам'ять, МіБ",
            "Лічильники процесу (від його запуску)",
            "Помилки",
        ],
        &rows,
    ));

    // The gateway counts a call site since its own start (`count`, `first_at`: one run); the
    // long-run total is the problem journal's occurrences of the same call site.
    let logs = sqlx::query(
        "SELECT l.level, l.location, l.target, l.count, l.first_at, l.last_at, l.last_message, \
         (SELECT COALESCE(SUM(o.count), 0) FROM problem_occurrences o \
          JOIN problems p ON p.fingerprint = o.fingerprint \
          WHERE o.install_id = l.install_id AND p.source = 'LOG' AND p.code = l.location \
          AND p.kind = 'LOG_' || l.level) \
         FROM log_errors l WHERE l.install_id = ? ORDER BY l.last_at DESC LIMIT 50",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let rows: Vec<Vec<String>> = logs
        .iter()
        .map(|r| {
            vec![
                opt(&s(r, 0)),
                opt(&s(r, 1)),
                opt(&s(r, 2)),
                n(r, 3).to_string(),
                when(st, &s(r, 4)),
                when(st, &s(r, 5)),
                n(r, 7).to_string(),
                opt(&s(r, 6)),
            ]
        })
        .collect();
    b.push_str("<h2>Помилки журналу</h2>");
    b.push_str(&table(
        &[
            "Рівень",
            "Місце",
            "Ціль",
            "Разів від запуску шлюзу",
            "Вперше від запуску шлюзу",
            "Востаннє",
            "Разів усього (журнал проблем)",
            "Повідомлення",
        ],
        &rows,
    ));

    b.push_str("<h2>ПК</h2>");
    // Which build runs here beside the Windows it runs on (32-bit builds for old Windows).
    let host = s(&i, 12);
    b.push_str(&table(
        &[
            "Збірка для",
            "ОС",
            "Версія ОС",
            "Збірка ОС",
            "Архітектура ПК",
        ],
        &[vec![
            opt(&s(&i, 16)),
            host_field(&host, "os_family"),
            host_field(&host, "os_version"),
            host_field(&host, "os_build"),
            host_field(&host, "arch"),
        ]],
    ));
    b.push_str(&json_table(&host));
    b.push_str("<h2>Процес</h2>");
    b.push_str(&json_table(&s(&i, 13)));

    let vers = sqlx::query(
        "SELECT version, build, first_seen_at, last_seen_at FROM installation_versions \
         WHERE install_id = ? ORDER BY first_seen_at DESC",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let rows: Vec<Vec<String>> = vers
        .iter()
        .map(|r| {
            vec![
                opt(&s(r, 0)),
                opt(&s(r, 1).filter(|b| !b.is_empty())),
                when(st, &s(r, 2)),
                when(st, &s(r, 3)),
            ]
        })
        .collect();
    b.push_str("<h2>Версії</h2>");
    b.push_str(&table(&["Версія", "Збірка", "Вперше", "Востаннє"], &rows));
    Ok(Some((title, b)))
}

#[derive(Deserialize)]
struct InstallForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    time_zone: String,
    #[serde(default)]
    quiet_from: String,
    #[serde(default)]
    quiet_to: String,
}

async fn installation_save(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<InstallForm>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !csrf_ok(&csrf, &f.csrf) {
        return forbidden();
    }
    let tz_ok = f.time_zone.trim().parse::<chrono_tz::Tz>().is_ok();
    let hm_ok = crate::silence::parse_hm(&f.quiet_from).is_some()
        && crate::silence::parse_hm(&f.quiet_to).is_some();
    if !tz_ok || !hm_ok {
        return (StatusCode::BAD_REQUEST, "часовий пояс або години (ГГ:ХХ)").into_response();
    }
    let _w = st.write_lock.lock().await;
    if let Err(e) = crate::store::set_label(&st.pool, &id, Some(&f.label)).await {
        return server_error(e);
    }
    let r = sqlx::query(
        "UPDATE installations SET time_zone = ?, quiet_from = ?, quiet_to = ? WHERE install_id = ?",
    )
    .bind(f.time_zone.trim())
    .bind(f.quiet_from.trim())
    .bind(f.quiet_to.trim())
    .bind(&id)
    .execute(&st.pool)
    .await;
    match r {
        Ok(_) => {
            Redirect::to(&format!("{}/install/{}", st.cfg.base_path, seg(&id))).into_response()
        }
        Err(e) => server_error(e),
    }
}

#[derive(Deserialize)]
struct PaceForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    every: String,
    #[serde(default, rename = "for")]
    lasts: String,
    #[serde(default)]
    act: String,
}

/// Ask the installation for more frequent reports for a while, or take that back (as
/// `prro-collector set-pace` / `clear-pace`).
async fn pace_save(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<PaceForm>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !csrf_ok(&csrf, &f.csrf) {
        return forbidden();
    }
    let _w = st.write_lock.lock().await;
    let done = match f.act.as_str() {
        "clear" => crate::pace::clear(&st.pool, Some(&id)).await,
        "set" => {
            let (Ok(every_s), Ok(for_s)) = (
                crate::pace::parse_every(&f.every),
                crate::pace::parse_for(&f.lasts),
            ) else {
                return (
                    StatusCode::BAD_REQUEST,
                    "секунди (від 30) і час: 30m, 2h, до 24h",
                )
                    .into_response();
            };
            crate::pace::set(&st.pool, Some(&id), every_s, for_s, st.now()).await
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    match done {
        Ok(_) => {
            Redirect::to(&format!("{}/install/{}", st.cfg.base_path, seg(&id))).into_response()
        }
        Err(e) => server_error(e),
    }
}

#[derive(Deserialize)]
struct ChannelForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    act: String,
}

/// Wish another update channel for the installation, or take that back (as `prro-collector
/// set-channel` / `clear-channel`).
async fn channel_save(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<ChannelForm>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !csrf_ok(&csrf, &f.csrf) {
        return forbidden();
    }
    let _w = st.write_lock.lock().await;
    let done = match f.act.as_str() {
        "clear" => crate::channel::clear(&st.pool, Some(&id)).await,
        "set" => {
            let Ok(channel) = crate::channel::parse(&f.channel) else {
                return (
                    StatusCode::BAD_REQUEST,
                    "назва каналу: від 1 до 32 символів a-z, 0-9 і «-», не з «-» на початку",
                )
                    .into_response();
            };
            crate::channel::set(&st.pool, Some(&id), &channel, st.now()).await
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    match done {
        Ok(_) => {
            Redirect::to(&format!("{}/install/{}", st.cfg.base_path, seg(&id))).into_response()
        }
        Err(e) => server_error(e),
    }
}

#[derive(Deserialize)]
struct OfflineForm {
    #[serde(default)]
    csrf: String,
    /// Empty — every register of the installation.
    #[serde(default)]
    register: String,
    #[serde(default, rename = "for")]
    lasts: String,
    #[serde(default)]
    act: String,
}

/// Wish the installation's register (or all of them) offline for a term, or that ended (as
/// `prro-collector force-offline` / `return-online`).
async fn offline_save(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<OfflineForm>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !csrf_ok(&csrf, &f.csrf) {
        return forbidden();
    }
    let which = crate::forced_offline::Which {
        install_id: Some(&id),
        fiscal_number: (!f.register.is_empty()).then_some(f.register.as_str()),
    };
    let _w = st.write_lock.lock().await;
    let done = match f.act.as_str() {
        "return" => crate::forced_offline::end(&st.pool, which, st.now()).await,
        "force" => {
            let Ok(for_s) = crate::forced_offline::parse_term(&f.lasts) else {
                return (StatusCode::BAD_REQUEST, "строк: 30m, 2h; від 1m").into_response();
            };
            crate::forced_offline::force(&st.pool, which, for_s, st.now()).await
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    match done {
        Ok(0) => (StatusCode::NOT_FOUND, "такої каси на цьому ПК немає").into_response(),
        Ok(_) => {
            Redirect::to(&format!("{}/install/{}", st.cfg.base_path, seg(&id))).into_response()
        }
        Err(e) => server_error(e),
    }
}

#[derive(Deserialize)]
struct StatusFilter {
    status: Option<String>,
}

async fn problems(
    State(st): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<StatusFilter>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let status = q.status.filter(|s| STATUSES.contains(&s.as_str()));
    let since = st.local_day(st.now() - Duration::days(7));
    let rows = sqlx::query(
        "SELECT p.fingerprint, p.class, p.source, p.kind, p.code, p.status, p.fixed_in_version, \
         p.regressed_version, p.first_seen_at, p.last_seen_at, p.first_seen_version, p.total_count, \
         (SELECT COUNT(DISTINCT o.install_id) FROM problem_occurrences o WHERE o.fingerprint = p.fingerprint), \
         (SELECT GROUP_CONCAT(DISTINCT o.version) FROM problem_occurrences o WHERE o.fingerprint = p.fingerprint), \
         (SELECT COALESCE(SUM(o.count), 0) FROM problem_occurrences o WHERE o.fingerprint = p.fingerprint AND o.day >= ?), \
         (SELECT COALESCE(SUM(d.count), 0) FROM daily_docs d WHERE d.day >= ? AND d.install_id IN \
            (SELECT o.install_id FROM problem_occurrences o WHERE o.fingerprint = p.fingerprint)), \
         (SELECT GROUP_CONCAT(DISTINCT o.install_id) FROM problem_occurrences o \
            WHERE o.fingerprint = p.fingerprint) \
         FROM problems p WHERE (? IS NULL OR p.status = ?) ORDER BY p.last_seen_at DESC LIMIT 500",
    )
    .bind(&since)
    .bind(&since)
    .bind(&status)
    .bind(&status)
    .fetch_all(&st.pool)
    .await;
    let (rows, names) = match (rows, pc_names(&st).await) {
        (Ok(r), Ok(n)) => (r, n),
        (Err(e), _) | (_, Err(e)) => return server_error(e),
    };
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let fp = s(r, 0).unwrap_or_default();
            let (n7, docs) = (n(r, 14), n(r, 15));
            let rate = if docs > 0 {
                format!("{:.2}", n7 as f64 * 1000.0 / docs as f64)
            } else {
                "—".into()
            };
            let mut status = opt(&s(r, 5));
            if let Some(v) = s(r, 6) {
                status.push_str(&format!(" у {}", esc(&v)));
            }
            if let Some(v) = s(r, 7) {
                status.push_str(&format!(" <span class=\"b r\">регресія {}</span>", esc(&v)));
            }
            let pcs: Vec<String> = s(r, 16)
                .unwrap_or_default()
                .split(',')
                .filter(|i| !i.is_empty())
                .map(|i| {
                    let name = names
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| crate::names::short_id(i));
                    link(&st, &format!("/install/{}", seg(i)), &name)
                })
                .collect();
            vec![
                link(&st, &format!("/problem/{}", seg(&fp)), &fp),
                opt(&s(r, 1)),
                format!("{}/{}/{}", opt(&s(r, 2)), opt(&s(r, 3)), opt(&s(r, 4))),
                status,
                n(r, 12).to_string(),
                if pcs.is_empty() {
                    "—".into()
                } else {
                    pcs.join(", ")
                },
                opt(&s(r, 13)),
                rate,
                n(r, 11).to_string(),
                format!("{} ({})", when(&st, &s(r, 8)), opt(&s(r, 10))),
                when(&st, &s(r, 9)),
            ]
        })
        .collect();
    let b = esc(&st.cfg.base_path);
    let mut body = format!("<p>Фільтр: <a href=\"{b}/problems\">усі</a>");
    for s in STATUSES {
        body.push_str(&format!(" · <a href=\"{b}/problems?status={s}\">{s}</a>"));
    }
    body.push_str("</p>");
    body.push_str(&table(
        &[
            "Відбиток",
            "Клас",
            "Джерело/вид/код",
            "Статус",
            "Установок",
            "ПК",
            "Версії",
            "На 1000 док. (7 дн)",
            "Разів усього",
            "Вперше (версія)",
            "Востаннє",
        ],
        &rows,
    ));
    page(&st, "Проблеми", Some(&csrf), &body)
}

async fn problem(State(st): State<Shared>, headers: HeaderMap, Path(fp): Path<String>) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match problem_body(&st, &fp, &csrf).await {
        Ok(Some(body)) => page(&st, &format!("Проблема {fp}"), Some(&csrf), &body),
        Ok(None) => (StatusCode::NOT_FOUND, "немає такої проблеми").into_response(),
        Err(e) => server_error(e),
    }
}

async fn problem_body(st: &AppState, fp: &str, csrf: &str) -> sqlx::Result<Option<String>> {
    let Some(p) = sqlx::query(
        "SELECT class, source, kind, code, status, fixed_in_version, note, first_seen_at, \
         last_seen_at, first_seen_version, last_seen_version, total_count, regressed_at, \
         regressed_version FROM problems WHERE fingerprint = ?",
    )
    .bind(fp)
    .fetch_optional(&st.pool)
    .await?
    else {
        return Ok(None);
    };
    let mut b = table(
        &[
            "Клас",
            "Джерело",
            "Вид",
            "Код",
            "Статус",
            "Виправлено у",
            "Вперше",
            "Востаннє",
            "Разів",
            "Регресія",
        ],
        &[vec![
            opt(&s(&p, 0)),
            opt(&s(&p, 1)),
            opt(&s(&p, 2)),
            opt(&s(&p, 3)),
            opt(&s(&p, 4)),
            opt(&s(&p, 5)),
            format!("{} ({})", when(st, &s(&p, 7)), opt(&s(&p, 9))),
            format!("{} ({})", when(st, &s(&p, 8)), opt(&s(&p, 10))),
            n(&p, 11).to_string(),
            match s(&p, 13) {
                Some(v) => format!("{} у {}", when(st, &s(&p, 12)), esc(&v)),
                None => "—".into(),
            },
        ]],
    );
    let current = s(&p, 4).unwrap_or_default();
    let mut options = String::new();
    for s in STATUSES {
        let sel = if s == current { " selected" } else { "" };
        options.push_str(&format!("<option value=\"{s}\"{sel}>{s}</option>"));
    }
    b.push_str(&format!(
        "<h2>Статус</h2><form method=\"post\" action=\"{}/problem/{}\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <select name=\"status\">{options}</select> \
         <label>виправлено у версії <input name=\"fixed_in\" value=\"{}\"></label><br>\
         <label>Нотатка<br><textarea name=\"note\" rows=\"3\" cols=\"80\">{}</textarea></label><br>\
         <button>Зберегти</button></form>",
        esc(&st.cfg.base_path),
        seg(fp),
        esc(csrf),
        esc(s(&p, 5).as_deref().unwrap_or("")),
        esc(s(&p, 6).as_deref().unwrap_or("")),
    ));
    let occ = sqlx::query(
        "SELECT o.install_id, i.label, o.register_ordinal, o.version, o.day, o.count, \
         i.host_json FROM problem_occurrences o \
         LEFT JOIN installations i ON i.install_id = o.install_id \
         WHERE o.fingerprint = ? ORDER BY o.day DESC, o.count DESC LIMIT 300",
    )
    .bind(fp)
    .fetch_all(&st.pool)
    .await?;
    let rows: Vec<Vec<String>> = occ
        .iter()
        .map(|r| {
            let id = s(r, 0).unwrap_or_default();
            let ord = n(r, 2);
            vec![
                link(
                    st,
                    &format!("/install/{}", seg(&id)),
                    &crate::names::pc_name(s(r, 1).as_deref(), s(r, 6).as_deref(), &id),
                ),
                if ord < 0 {
                    "—".into()
                } else {
                    ord.to_string()
                },
                opt(&s(r, 3)),
                opt(&s(r, 4)),
                n(r, 5).to_string(),
            ]
        })
        .collect();
    b.push_str("<h2>Випадки</h2>");
    b.push_str(&table(&["ПК", "Каса", "Версія", "День", "Разів"], &rows));
    let cases = sqlx::query(
        "SELECT received_at, install_id, register_ordinal, fiscal_number, local_number, body \
         FROM cases WHERE problem_fingerprint = ? ORDER BY received_at DESC LIMIT 20",
    )
    .bind(fp)
    .fetch_all(&st.pool)
    .await?;
    b.push_str("<h2>Документи (рівень 2)</h2>");
    if cases.is_empty() {
        b.push_str("<p class=\"m\">немає</p>");
    }
    let names = if cases.is_empty() {
        Default::default()
    } else {
        pc_names(st).await?
    };
    for c in &cases {
        let body = s(c, 5).unwrap_or_default();
        let pretty = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or(body);
        let id = s(c, 1).unwrap_or_default();
        b.push_str(&format!(
            "<h3>{} · ПК {} · каса {} · ФН {} · ЛНД {}</h3><pre>{}</pre>",
            when(st, &s(c, 0)),
            esc(&names
                .get(&id)
                .cloned()
                .unwrap_or_else(|| crate::names::short_id(&id))),
            n(c, 2),
            opt(&s(c, 3)),
            n(c, 4),
            esc(crate::util::truncate(&pretty, 64 * 1024)),
        ));
    }
    Ok(Some(b))
}

#[derive(Deserialize)]
struct StatusForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    fixed_in: String,
    #[serde(default)]
    note: String,
}

async fn problem_save(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(fp): Path<String>,
    Form(f): Form<StatusForm>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !csrf_ok(&csrf, &f.csrf) {
        return forbidden();
    }
    let _w = st.write_lock.lock().await;
    match set_problem_status(&st.pool, &fp, &f.status, Some(&f.fixed_in), Some(&f.note)).await {
        Ok(true) => {
            Redirect::to(&format!("{}/problem/{}", st.cfg.base_path, seg(&fp))).into_response()
        }
        Ok(false) => (
            StatusCode::BAD_REQUEST,
            "немає такої проблеми або статус «fixed» без версії",
        )
            .into_response(),
        Err(e) => server_error(e),
    }
}

async fn crashes(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let rows = sqlx::query(
        "SELECT g.location, g.version, g.first_at, g.last_at, g.count, g.fatal_count, g.last_git_sha, \
         g.last_message, g.backtrace_json, \
         (SELECT COUNT(DISTINCT e.install_id) FROM crash_events e WHERE e.location = g.location AND e.version = g.version) \
         FROM crash_groups g ORDER BY g.last_at DESC LIMIT 200",
    )
    .fetch_all(&st.pool)
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => return server_error(e),
    };
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let bt: Vec<String> = s(r, 8)
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            vec![
                opt(&s(r, 0)),
                opt(&s(r, 1)),
                opt(&s(r, 6)),
                when(&st, &s(r, 2)),
                when(&st, &s(r, 3)),
                format!("{} (аварійних {})", n(r, 4), n(r, 5)),
                n(r, 9).to_string(),
                opt(&s(r, 7)),
                format!("<pre>{}</pre>", esc(&bt.join("\n"))),
            ]
        })
        .collect();
    let body = table(
        &[
            "Місце",
            "Версія",
            "Коміт",
            "Вперше",
            "Востаннє",
            "Разів",
            "Установок",
            "Повідомлення (рівень 2)",
            "Стек",
        ],
        &rows,
    );
    page(&st, "Падіння", Some(&csrf), &body)
}

async fn versions(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let now_rows = sqlx::query(
        "SELECT COALESCE(current_version, '—'), current_build, build_target, COUNT(*) \
         FROM installations GROUP BY 1, 2, 3 ORDER BY 4 DESC",
    )
    .fetch_all(&st.pool)
    .await;
    let hist = sqlx::query(
        "SELECT version, build, MIN(first_seen_at), MAX(last_seen_at), COUNT(DISTINCT install_id) \
         FROM installation_versions GROUP BY version, build ORDER BY MIN(first_seen_at) DESC",
    )
    .fetch_all(&st.pool)
    .await;
    let (now_rows, hist) = match (now_rows, hist) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return server_error(e),
    };
    let mut body = String::from("<h2>Зараз</h2>");
    body.push_str(&table(
        &["Версія", "Збірка", "Збірка для", "Установок"],
        &now_rows
            .iter()
            .map(|r| {
                vec![
                    opt(&s(r, 0)),
                    opt(&s(r, 1)),
                    opt(&s(r, 2)),
                    n(r, 3).to_string(),
                ]
            })
            .collect::<Vec<_>>(),
    ));
    body.push_str("<h2>Історія</h2>");
    body.push_str(&table(
        &["Версія", "Збірка", "Вперше", "Востаннє", "Установок"],
        &hist
            .iter()
            .map(|r| {
                vec![
                    opt(&s(r, 0)),
                    opt(&s(r, 1).filter(|b| !b.is_empty())),
                    when(&st, &s(r, 2)),
                    when(&st, &s(r, 3)),
                    n(r, 4).to_string(),
                ]
            })
            .collect::<Vec<_>>(),
    ));
    page(&st, "Версії", Some(&csrf), &body)
}

/// Every installation's name ([`crate::names::pc_name`]), by id.
async fn pc_names(st: &AppState) -> sqlx::Result<BTreeMap<String, String>> {
    let rows: Vec<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT install_id, label, host_json FROM installations")
            .fetch_all(&st.pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, label, host)| {
            let name = crate::names::pc_name(label.as_deref(), host.as_deref(), &id);
            (id, name)
        })
        .collect())
}

/// «Сповіщення»: the alert log, newest first, with each row's delivery state, and the stored
/// morning and evening reports — what Telegram got, or would have got.
async fn alerts_page(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let reports = [crate::reports::MORNING_KIND, crate::reports::EVENING_KIND];
    let log = sqlx::query(
        "SELECT created_at, kind, status, sent_at, attempts, last_error, text FROM alerts_log \
         WHERE kind NOT IN (?, ?) ORDER BY created_at DESC, id DESC LIMIT 300",
    )
    .bind(reports[0])
    .bind(reports[1])
    .fetch_all(&st.pool)
    .await;
    let texts = sqlx::query(
        "SELECT created_at, kind, status, sent_at, text FROM alerts_log \
         WHERE kind IN (?, ?) ORDER BY created_at DESC, id ASC LIMIT 40",
    )
    .bind(reports[0])
    .bind(reports[1])
    .fetch_all(&st.pool)
    .await;
    let (log, texts) = match (log, texts) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return server_error(e),
    };
    let delivery = |status: &str, sent: &Option<String>| match status {
        "sent" => format!("<span class=\"b g\">надіслано</span> {}", when(&st, sent)),
        "expired" => "<span class=\"b r\">не доставлено (прострочено)</span>".to_string(),
        _ => "<span class=\"b y\">очікує</span>".to_string(),
    };
    let mut body = String::new();
    if !st.cfg.telegram.enabled() {
        body.push_str(
            "<p class=\"err\">Telegram не налаштовано: сповіщення чекають тут; коли його \
             налаштують, ті, що молодші за добу, буде надіслано, а старші — позначено \
             простроченими одним рядком.</p>",
        );
    }
    body.push_str("<h2>Журнал сповіщень</h2>");
    body.push_str(&table(
        &["Коли", "Вид", "Доставка", "Спроб", "Помилка", "Текст"],
        &log.iter()
            .map(|r| {
                vec![
                    when(&st, &s(r, 0)),
                    opt(&s(r, 1)),
                    delivery(&s(r, 2).unwrap_or_default(), &s(r, 3)),
                    n(r, 4).to_string(),
                    opt(&s(r, 5)),
                    opt(&s(r, 6)),
                ]
            })
            .collect::<Vec<_>>(),
    ));
    body.push_str("<h2>Ранкові та вечірні зведення</h2>");
    if texts.is_empty() {
        body.push_str("<p class=\"m\">немає</p>");
    }
    for r in &texts {
        let kind = if s(r, 1).as_deref() == Some(crate::reports::MORNING_KIND) {
            "ранкове"
        } else {
            "вечірнє"
        };
        body.push_str(&format!(
            "<h3>{} · {kind} · {}</h3><pre>{}</pre>",
            when(&st, &s(r, 0)),
            delivery(&s(r, 2).unwrap_or_default(), &s(r, 3)),
            opt(&s(r, 4))
        ));
    }
    page(&st, "Сповіщення", Some(&csrf), &body)
}

#[derive(Deserialize)]
struct SearchQ {
    #[serde(default)]
    q: String,
}

async fn search(
    State(st): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<SearchQ>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let q = q.q.trim().to_string();
    let rows = if q.is_empty() {
        Vec::new()
    } else {
        match sqlx::query(
            "SELECT DISTINCT i.install_id, i.label, r.ordinal, r.fiscal_number, r.tax_number, \
             r.org_name, r.point_name, r.address, c.name, i.host_json FROM installations i \
             LEFT JOIN registers r ON r.install_id = i.install_id \
             LEFT JOIN chains c ON c.tax_number = r.tax_number \
             WHERE r.fiscal_number = ? OR r.tax_number = ? OR i.install_id LIKE ? || '%' \
             OR instr(lower(i.label), lower(?)) > 0 OR instr(lower(r.org_name), lower(?)) > 0 \
             OR instr(lower(c.name), lower(?)) > 0 \
             LIMIT 100",
        )
        .bind(&q)
        .bind(&q)
        .bind(&q)
        .bind(&q)
        .bind(&q)
        .bind(&q)
        .fetch_all(&st.pool)
        .await
        {
            Ok(r) => r,
            Err(e) => return server_error(e),
        }
    };
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let id = s(r, 0).unwrap_or_default();
            vec![
                link(
                    &st,
                    &format!("/install/{}", seg(&id)),
                    &crate::names::pc_name(s(r, 1).as_deref(), s(r, 9).as_deref(), &id),
                ),
                esc(&id),
                r.try_get::<Option<i64>, _>(2)
                    .ok()
                    .flatten()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "—".into()),
                opt(&s(r, 3)),
                opt(&s(r, 4).map(|t| {
                    let b = crate::names::business_title(s(r, 5).as_deref(), &t);
                    match s(r, 8) {
                        Some(chain) => format!("{chain} / {b}"),
                        None => b,
                    }
                })),
                opt(&crate::names::shop_title(
                    s(r, 6).as_deref(),
                    s(r, 7).as_deref(),
                )),
            ]
        })
        .collect();
    let body = format!(
        "<p>Запит: <b>{}</b> (ФН, податковий номер, назва підприємства чи мережі, назва чи id \
         установки)</p>{}",
        esc(&q),
        table(
            &[
                "Установка",
                "Id",
                "Каса",
                "ФН",
                "Мережа / підприємство",
                "Точка"
            ],
            &rows
        )
    );
    page(&st, "Пошук", Some(&csrf), &body)
}
