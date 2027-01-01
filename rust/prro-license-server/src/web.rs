//! The pages' frame, in the collector's style: server-rendered HTML, one password, sessions in
//! memory, a lock-out on repeated failures, a CSRF token on every POST, every value escaped and a
//! CSP that forbids scripts altogether.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, Form, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use sha2::Sha256;

use crate::limits::{address_allowed, sender};
use crate::state::{AppState, LoginAttempts, LoginsOf, Session, Shared};
use crate::util::{ct_eq, random_hex};

pub const COOKIE: &str = "prro_licenses_session";

pub fn routes(base: &str) -> Router<Shared> {
    Router::new()
        .route(&format!("{base}/login"), get(login_page).post(login))
        .route(&format!("{base}/logout"), post(logout))
}

// ---------------------------------------------------------------- password

/// `pbkdf2-sha256$<iterations>$<salt hex>$<hash hex>`.
pub fn hash_password(password: &str, iterations: u32) -> String {
    let salt = hex::decode(random_hex(16)).expect("hex");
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
    if *scheme != "pbkdf2-sha256" || iterations == 0 || expected.len() != 32 {
        return false;
    }
    let mut out = [0u8; 32];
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

/// Text, or a dash where there is none.
pub fn opt(s: Option<&str>) -> String {
    match s {
        Some(s) if !s.is_empty() => esc(s),
        _ => "—".into(),
    }
}

/// A time in the configured zone.
pub fn when(st: &AppState, t: DateTime<Utc>) -> String {
    t.with_timezone(&st.tz).format("%d.%m.%Y %H:%M").to_string()
}

pub fn badge(class: &str, text: &str) -> String {
    format!("<span class=\"b {class}\">{}</span>", esc(text))
}

/// Cells are HTML already (escaped by the caller).
pub fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    if rows.is_empty() {
        return "<p class=\"m\">немає</p>".into();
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

const STYLE: &str = "body{font:14px/1.4 system-ui,sans-serif;margin:0;color:#222;background:#fafafa}\
header{background:#243;color:#fff;padding:8px 16px;display:flex;gap:16px;flex-wrap:wrap;align-items:center}\
header a{color:#fff}main{padding:16px;max-width:1300px}table{border-collapse:collapse;margin:8px 0;background:#fff}\
td,th{border:1px solid #ccc;padding:3px 6px;text-align:left;vertical-align:top}th{background:#eee}\
.b{padding:1px 6px;border-radius:8px;font-size:12px}.g{background:#cfc}.y{background:#ffc}.r{background:#fcc}.n{background:#ddd}\
.m{color:#777}form{margin:6px 0}form.i{display:inline;margin:0}input,select,textarea,button{font:inherit}.err{color:#a00}";

pub fn page(st: &AppState, title: &str, csrf: Option<&str>, body: &str) -> Response {
    let b = esc(&st.cfg.base_path);
    let nav = match csrf {
        Some(token) => format!(
            "<a href=\"{b}/\">Каси</a><a href=\"{b}/dealers\">Дилери</a>\
             <a href=\"{b}/attention\">Увага</a><a href=\"{b}/journal\">Журнал</a>\
             <form class=\"i\" method=\"get\" action=\"{b}/\"><input name=\"q\" \
             placeholder=\"ФН, податковий номер, клієнт\"></form>\
             <form class=\"i\" method=\"post\" action=\"{b}/logout\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{}\"><button>Вийти</button></form>",
            esc(token)
        ),
        None => String::new(),
    };
    let title = esc(title);
    let html = format!(
        "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} — ліцензії ПРРО</title><style>{STYLE}</style></head><body>\
         <header><b>Ліцензії ПРРО</b>{nav}</header><main><h1>{title}</h1>{body}</main></body></html>"
    );
    let mut resp = ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response();
    guard_headers(&mut resp);
    resp
}

/// The headers of everything behind the password.
pub fn guard_headers(resp: &mut Response) {
    let h = resp.headers_mut();
    for (name, value) in [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
             frame-ancestors 'none'; base-uri 'none'",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
}

pub fn server_error(e: impl std::fmt::Display) -> Response {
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
pub fn session(st: &AppState, headers: &HeaderMap) -> Result<String, Box<Response>> {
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

/// The session of a POST: signed in, and the form carries the session's token.
pub fn session_of_post(
    st: &AppState,
    headers: &HeaderMap,
    csrf: &str,
) -> Result<String, Box<Response>> {
    let expected = session(st, headers)?;
    if ct_eq(expected.as_bytes(), csrf.as_bytes()) {
        Ok(expected)
    } else {
        Err(Box::new((StatusCode::FORBIDDEN, "CSRF").into_response()))
    }
}

fn login_form(st: &AppState, message: Option<&str>) -> Response {
    let msg = message
        .map(|m| format!("<p class=\"err\">{}</p>", esc(m)))
        .unwrap_or_default();
    let closed = if st.cfg.ui.password_hash.is_none() {
        "<p class=\"err\">Вхід вимкнено: у конфігурації немає ui.password_hash.</p>"
    } else {
        ""
    };
    let body = format!(
        "{closed}{msg}<form method=\"post\" action=\"{}/login\">\
         <label>Пароль <input type=\"password\" name=\"password\" autofocus></label> \
         <button>Увійти</button></form>",
        esc(&st.cfg.base_path)
    );
    page(st, "Вхід", None, &body)
}

async fn login_page(State(st): State<Shared>) -> Response {
    login_form(&st, None)
}

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    password: String,
}

/// How many attempts one sender and everyone together have (everyone: 4 times as many).
fn attempts_allowed(st: &AppState, ip: Option<IpAddr>) -> [(LoginsOf, u32); 2] {
    let one = st.cfg.ui.lockout_failures.max(1);
    [
        (LoginsOf::Sender(ip), one),
        (LoginsOf::Everyone, one.saturating_mul(4)),
    ]
}

/// Take an attempt BEFORE the password is hashed: passwords sent at once are each counted before
/// any of them is judged. `false`: locked out, and nothing is counted. An attempt stays counted
/// (a failure) unless [`give_back`] says the password was right.
fn take_attempt(st: &AppState, ip: Option<IpAddr>) -> bool {
    let now = st.now();
    let window = Duration::minutes(st.cfg.ui.lockout_minutes);
    let allowed = attempts_allowed(st, ip);
    let mut logins = st.logins.lock().unwrap();
    // Forget what is over.
    logins.retain(|_, a| match a.locked_until {
        Some(until) => until > now,
        None => now - a.first_at <= window,
    });
    let locked = |of: &LoginsOf| logins.get(of).is_some_and(|a| a.locked_until.is_some());
    if allowed.iter().any(|(of, _)| locked(of)) {
        return false;
    }
    for (of, limit) in allowed {
        let a = logins.entry(of).or_insert(LoginAttempts {
            count: 0,
            first_at: now,
            locked_until: None,
        });
        a.count += 1;
        if a.count >= limit {
            a.locked_until = Some(now + window);
            tracing::warn!(
                everyone = of == LoginsOf::Everyone,
                "login attempts are used up"
            );
        }
    }
    true
}

/// The password was right: the sender begins anew, and everyone's count is as it was.
fn give_back(st: &AppState, ip: Option<IpAddr>) {
    let [(sender, _), (everyone, limit)] = attempts_allowed(st, ip);
    let mut logins = st.logins.lock().unwrap();
    logins.remove(&sender);
    if let Some(a) = logins.get_mut(&everyone) {
        a.count = a.count.saturating_sub(1);
        if a.count < limit {
            a.locked_until = None;
        }
    }
}

async fn login(
    State(st): State<Shared>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let ip = sender(&st, peer.map(|c| c.0), &headers);
    if !address_allowed(&st, ip) || !take_attempt(&st, ip) {
        let mut r = login_form(&st, Some("Забагато спроб. Спробуйте пізніше."));
        *r.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        return r;
    }
    let ok = match st.cfg.ui.password_hash.clone() {
        Some(hash) => tokio::task::spawn_blocking(move || verify_password(&hash, &form.password))
            .await
            .unwrap_or(false),
        None => false,
    };
    if !ok {
        let mut r = login_form(&st, Some("Невірний пароль."));
        *r.status_mut() = StatusCode::UNAUTHORIZED;
        return r;
    }
    give_back(&st, ip);
    let token = random_hex(32);
    let hours = st.cfg.ui.session_hours.max(1);
    st.sessions.lock().unwrap().insert(
        token.clone(),
        Session {
            csrf: random_hex(16),
            expires: st.now() + Duration::hours(hours),
        },
    );
    let path = match st.cfg.base_path.as_str() {
        "" => "/",
        base => base,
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
    if let Err(r) = session_of_post(&st, &headers, &f.csrf) {
        return *r;
    }
    if let Some(t) = cookie_value(&headers) {
        st.sessions.lock().unwrap().remove(&t);
    }
    Redirect::to(&format!("{}/login", st.cfg.base_path)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_hash_verifies_its_own_password_only() {
        let h = hash_password("correct horse", 1000);
        assert!(verify_password(&h, "correct horse"));
        assert!(!verify_password(&h, "correct horsf"));
        for bad in ["", "x", "pbkdf2-sha256$0$00$00", "pbkdf2-sha256$1000$00$"] {
            assert!(!verify_password(bad, ""), "{bad:?}");
        }
    }
}
