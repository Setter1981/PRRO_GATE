//! Shared harness of the admin page tests: real migrated main + secure databases in a temp
//! dir, the admin router driven with `oneshot` (no socket), a manual clock.
#![allow(dead_code)]

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, TimeZone, Utc};
use prro::admin_ui::{self, AdminUiState};
use prro::db::{open_pool, open_secure_pool};
use prro::services::time_budget::Clock;
use sqlx::SqlitePool;
use tower::ServiceExt;

pub const BOUND: &str = "127.0.0.1:18090";
pub const HOST: &str = "127.0.0.1:18090";
pub const ORIGIN: &str = "http://127.0.0.1:18090";

/// A clock the test moves by hand.
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn advance_secs(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc.timestamp_opt(self.0.load(Ordering::SeqCst), 0)
            .single()
            .expect("valid instant")
    }
}

pub struct Ui {
    pub _dir: tempfile::TempDir,
    pub main: SqlitePool,
    pub secure: SqlitePool,
    pub clock: Arc<ManualClock>,
    pub router: Router,
}

pub async fn ui() -> Ui {
    ui_with(None).await
}

/// [`ui`] with the backup block of the overview reporting on `backup`.
pub async fn ui_with(backup: Option<prro::config::BackupCfg>) -> Ui {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db")).await.expect("main");
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("secure");
    let clock = Arc::new(ManualClock(AtomicI64::new(Utc::now().timestamp())));
    // A small KDF work factor: these tests are about the flow, not the cost.
    let state = AdminUiState::with_clock(
        main.clone(),
        secure.clone(),
        None,
        BOUND.parse().unwrap(),
        clock.clone(),
        10,
    );
    let state = match backup {
        Some(cfg) => state.with_backup(cfg),
        None => state,
    };
    Ui {
        _dir: dir,
        main,
        secure,
        clock,
        router: admin_ui::router(state),
    }
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Resp {
    pub fn location(&self) -> Option<&str> {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
    }

    pub fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect()
    }

    /// The value a `Set-Cookie` gives cookie `name`.
    pub fn cookie_value(&self, name: &str) -> Option<String> {
        self.set_cookies().into_iter().find_map(|c| {
            c.split(';')
                .next()
                .and_then(|kv| kv.split_once('='))
                .filter(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        })
    }

    /// The first `name="csrf" value="…"` of the page.
    pub fn csrf(&self) -> String {
        let marker = "name=\"csrf\" value=\"";
        let start = self.body.find(marker).expect("csrf field") + marker.len();
        let end = self.body[start..].find('"').unwrap() + start;
        self.body[start..end].to_string()
    }
}

pub async fn send(router: &Router, req: Request<Body>) -> Resp {
    let resp = router.clone().oneshot(req).await.expect("router");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    Resp {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).expect("utf-8"),
    }
}

pub fn get(path: &str, cookie: Option<&str>) -> Request<Body> {
    let mut b = Request::get(path).header(header::HOST, HOST);
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    b.body(Body::empty()).unwrap()
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A same-origin form POST (Host + Origin set).
pub fn post(path: &str, cookie: Option<&str>, form: &[(&str, &str)]) -> Request<Body> {
    post_with(path, cookie, form, Some(ORIGIN))
}

pub fn post_with(
    path: &str,
    cookie: Option<&str>,
    form: &[(&str, &str)],
    origin: Option<&str>,
) -> Request<Body> {
    let body = form
        .iter()
        .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let mut b = Request::post(path)
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(o) = origin {
        b = b.header(header::ORIGIN, o);
    }
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    b.body(Body::from(body)).unwrap()
}

/// Open the sign-in page and submit `pin`; returns the POST's response.
pub async fn try_login(ui: &Ui, pin: &str) -> Resp {
    let page = send(&ui.router, get("/login", None)).await;
    assert_eq!(page.status, StatusCode::OK);
    let token = page
        .cookie_value("prro_login_csrf")
        .expect("login csrf cookie");
    assert_eq!(
        page.csrf(),
        token,
        "double-submit: form token = cookie token"
    );
    send(
        &ui.router,
        post(
            "/login",
            Some(&format!("prro_login_csrf={token}")),
            &[("csrf", &token), ("pin", pin)],
        ),
    )
    .await
}

/// Sign in with `pin`; returns the `Cookie` header value of the session.
pub async fn login(ui: &Ui, pin: &str) -> String {
    let r = try_login(ui, pin).await;
    assert_eq!(
        r.status,
        StatusCode::SEE_OTHER,
        "login with {pin}: {}",
        r.body
    );
    assert_eq!(r.location(), Some("/"));
    format!(
        "prro_admin={}",
        r.cookie_value("prro_admin").expect("session cookie")
    )
}

/// The text a person sees: every tag (with its attributes — links, CSRF tokens, hex ids)
/// removed, so a number search cannot hit a random token or an id by chance.
pub fn visible_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Does `token` occur in `text` as a token of its own — not inside a longer run of letters
/// or digits (`910` in `a910b` or `19101` does not count; `910` in `№ 910,` does)?
pub fn has_token(text: &str, token: &str) -> bool {
    text.match_indices(token).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + token.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Audit rows of the admin page, oldest first: (event_type, payload).
pub async fn admin_audit(main: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT event_type, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE entity_type = 'admin_ui' ORDER BY audit_id",
    )
    .fetch_all(main)
    .await
    .unwrap()
}
