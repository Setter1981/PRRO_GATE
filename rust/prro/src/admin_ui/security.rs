//! The admin page's protections: the `Host` check (DNS rebinding), the `Origin`/`Referer`
//! check on POST, the security headers, the session store (random 256-bit token,
//! `HttpOnly` + `SameSite=Strict` cookie, 15-minute idle timeout) and CSRF tokens.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;

use axum::http::{header, HeaderMap, HeaderValue, Method};
use axum::response::Response;
use chrono::{DateTime, Duration, Utc};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

use super::pin::constant_time_eq;
use crate::db::repositories::ui_credentials::UiRole;

/// Session cookie name.
pub const SESSION_COOKIE: &str = "prro_admin";
/// Sign-in form CSRF cookie name (double-submit: the cookie and the form field must match).
pub const LOGIN_CSRF_COOKIE: &str = "prro_login_csrf";
/// Idle time after which a session is gone.
pub const IDLE_TIMEOUT_MINUTES: i64 = 15;

/// The Content-Security-Policy: nothing from anywhere but this origin, no scripts at all.
pub const CSP: &str = "default-src 'none'; style-src 'self'; img-src 'self'; form-action 'self'; \
                       frame-ancestors 'none'; base-uri 'none'";

/// The print page's policy (`admin_ui::print`, receipt printing slice B1): [`CSP`] plus
/// same-origin script FILES — the page's two fixed scripts under `/static/druk/` (the «Друк»
/// button, and print-on-load when asked). Inline scripts and event attributes stay refused (no
/// `'unsafe-inline'`), and `nosniff` keeps any other same-origin answer from running as one.
pub const PRINT_CSP: &str = "default-src 'none'; style-src 'self'; img-src 'self'; \
                             script-src 'self'; form-action 'self'; frame-ancestors 'none'; \
                             base-uri 'none'";

/// Marks a response as the print page: [`apply_headers`] gives it [`PRINT_CSP`] instead of
/// [`CSP`]. Only the admin UI's own modules can attach it; a handler never writes the policy
/// header itself.
#[derive(Debug, Clone, Copy)]
pub(super) struct PrintPagePolicy;

/// 32 random bytes as 64 lowercase hex characters.
pub fn random_token() -> String {
    let mut b = [0u8; 32];
    OsRng.fill_bytes(&mut b);
    hex(&b)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `Host` values and POST origins the page answers to.
#[derive(Debug, Clone)]
pub struct Origins {
    hosts: Vec<String>,
    origins: Vec<String>,
}

impl Origins {
    /// For a listener bound at `bound`: the bound address itself, `localhost:<port>` and
    /// `127.0.0.1:<port>`.
    pub fn for_bound(bound: SocketAddr) -> Self {
        let port = bound.port();
        let mut hosts = vec![
            bound.to_string().to_ascii_lowercase(),
            format!("localhost:{port}"),
            format!("127.0.0.1:{port}"),
        ];
        hosts.dedup();
        let origins = hosts.iter().map(|h| format!("http://{h}")).collect();
        Self { hosts, origins }
    }

    /// Is the request's `Host` one of ours? A missing or unreadable `Host` is not.
    pub fn host_ok(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(|h| h.trim().to_ascii_lowercase())
            .is_some_and(|h| self.hosts.contains(&h))
    }

    /// For a POST: `Origin` must be ours; without `Origin`, `Referer` must start with one of
    /// ours followed by `/`; with neither, the request is refused.
    pub fn post_origin_ok(&self, method: &Method, headers: &HeaderMap) -> bool {
        if method != Method::POST {
            return true;
        }
        if let Some(origin) = headers.get(header::ORIGIN) {
            return origin
                .to_str()
                .ok()
                .map(|o| o.trim().to_ascii_lowercase())
                .is_some_and(|o| self.origins.contains(&o));
        }
        headers
            .get(header::REFERER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_ascii_lowercase)
            .is_some_and(|r| {
                self.origins.iter().any(|o| {
                    r.strip_prefix(o.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                })
            })
    }
}

/// Put the security headers on every response.
pub fn apply_headers(resp: &mut Response) {
    let csp = if resp.extensions().get::<PrintPagePolicy>().is_some() {
        PRINT_CSP
    } else {
        CSP
    };
    let h = resp.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(csp),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
}

/// The value of cookie `name` in the request, if any.
pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim().to_string())
}

/// A `Set-Cookie` value: `HttpOnly; SameSite=Strict; Path=/`.
pub fn set_cookie(name: &str, value: &str) -> String {
    format!("{name}={value}; HttpOnly; SameSite=Strict; Path=/")
}

/// A `Set-Cookie` value that deletes the cookie.
pub fn clear_cookie(name: &str) -> String {
    format!("{name}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

/// A signed-in session.
#[derive(Debug, Clone)]
pub struct Session {
    pub role: UiRole,
    pub subject: String,
    /// The CSRF token every POST form of this session carries.
    pub csrf: String,
    last_seen: DateTime<Utc>,
}

impl Session {
    /// Does `form_token` match this session's CSRF token?
    pub fn csrf_ok(&self, form_token: Option<&str>) -> bool {
        form_token.is_some_and(|t| constant_time_eq(t.as_bytes(), self.csrf.as_bytes()))
    }
}

/// In-memory sessions, keyed by the SHA-256 of the token (the token itself is only in the
/// browser's cookie). A restart signs everybody out — by design.
#[derive(Debug, Default)]
pub struct Sessions {
    inner: Mutex<HashMap<[u8; 32], Session>>,
}

fn key(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl Sessions {
    /// Start a session; returns the token for the cookie.
    pub fn create(&self, role: UiRole, subject: &str, now: DateTime<Utc>) -> String {
        let token = random_token();
        let session = Session {
            role,
            subject: subject.to_string(),
            csrf: random_token(),
            last_seen: now,
        };
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Drop idle sessions while here, so the map cannot grow without bound.
        map.retain(|_, s| now - s.last_seen <= Duration::minutes(IDLE_TIMEOUT_MINUTES));
        map.insert(key(&token), session);
        token
    }

    /// The live session for the request's cookie, touching its idle clock; an idle-expired
    /// one is removed and `None` returned.
    pub fn current(&self, headers: &HeaderMap, now: DateTime<Utc>) -> Option<Session> {
        self.find(headers, now, true)
    }

    /// [`Self::current`] for a request the page made by itself: the idle clock goes on.
    pub fn unattended(&self, headers: &HeaderMap, now: DateTime<Utc>) -> Option<Session> {
        self.find(headers, now, false)
    }

    fn find(&self, headers: &HeaderMap, now: DateTime<Utc>, touch: bool) -> Option<Session> {
        let token = cookie(headers, SESSION_COOKIE)?;
        if token.len() != 64 {
            return None;
        }
        let k = key(&token);
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let expired = match map.get_mut(&k) {
            None => return None,
            Some(s) if now - s.last_seen > Duration::minutes(IDLE_TIMEOUT_MINUTES) => true,
            Some(s) => {
                if touch {
                    s.last_seen = now;
                }
                return Some(s.clone());
            }
        };
        if expired {
            map.remove(&k);
        }
        None
    }

    /// End the session of the request's cookie.
    pub fn remove(&self, headers: &HeaderMap) {
        if let Some(token) = cookie(headers, SESSION_COOKIE) {
            let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            map.remove(&key(&token));
        }
    }

    /// End every session of `(role, subject)` — after a PIN change.
    pub fn remove_subject(&self, role: UiRole, subject: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, s| !(s.role == role && s.subject == subject));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie_headers(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("{SESSION_COOKIE}={token}")).unwrap(),
        );
        h
    }

    /// Starting a session prunes only sessions idle for MORE than 15 minutes.
    #[test]
    fn pruning_keeps_a_session_idle_for_exactly_the_timeout() {
        let s = Sessions::default();
        let t0 = Utc::now();
        let first = s.create(UiRole::Admin, "admin", t0);
        let at = t0 + Duration::minutes(IDLE_TIMEOUT_MINUTES);
        s.create(UiRole::Admin, "admin", at);
        assert!(s.current(&cookie_headers(&first), at).is_some());
        let later = at + Duration::minutes(IDLE_TIMEOUT_MINUTES) + Duration::seconds(1);
        s.create(UiRole::Admin, "admin", later);
        assert!(s.current(&cookie_headers(&first), later).is_none());
    }

    /// A PIN change ends the sessions of THAT (role, subject) only: another subject of the
    /// same role, and the same subject id under another role, keep theirs; a session
    /// started afterwards (the browser that changed the PIN) is alive.
    #[test]
    fn remove_subject_ends_only_that_subjects_sessions() {
        let s = Sessions::default();
        let t = Utc::now();
        let admin = s.create(UiRole::Admin, "admin", t);
        let other_admin = s.create(UiRole::Admin, "other", t);
        let cashier_same_id = s.create(UiRole::Cashier, "admin", t);
        let cashier = s.create(UiRole::Cashier, "1234567890", t);
        s.remove_subject(UiRole::Admin, "admin");
        assert!(s.current(&cookie_headers(&admin), t).is_none());
        for kept in [&other_admin, &cashier_same_id, &cashier] {
            assert!(s.current(&cookie_headers(kept), t).is_some());
        }
        let fresh = s.create(UiRole::Admin, "admin", t);
        assert!(s.current(&cookie_headers(&fresh), t).is_some());
    }

    #[test]
    fn tokens_are_256_bit_and_distinct() {
        let a = random_token();
        assert_eq!(a.len(), 64);
        assert_ne!(a, random_token());
    }

    #[test]
    fn host_allow_list() {
        let o = Origins::for_bound("127.0.0.1:8090".parse().unwrap());
        let mut h = HeaderMap::new();
        for (host, ok) in [
            ("127.0.0.1:8090", true),
            ("localhost:8090", true),
            ("LOCALHOST:8090", true),
            ("evil.example:8090", false),
            ("127.0.0.1:8091", false),
            ("127.0.0.1", false),
        ] {
            h.insert(header::HOST, HeaderValue::from_str(host).unwrap());
            assert_eq!(o.host_ok(&h), ok, "{host}");
        }
        assert!(!o.host_ok(&HeaderMap::new()));
    }

    #[test]
    fn referer_must_be_followed_by_a_path() {
        let o = Origins::for_bound("127.0.0.1:8090".parse().unwrap());
        let mut h = HeaderMap::new();
        h.insert(
            header::REFERER,
            HeaderValue::from_static("http://127.0.0.1:8090/pin"),
        );
        assert!(o.post_origin_ok(&Method::POST, &h));
        h.insert(
            header::REFERER,
            HeaderValue::from_static("http://127.0.0.1:80901/pin"),
        );
        assert!(!o.post_origin_ok(&Method::POST, &h));
        assert!(!o.post_origin_ok(&Method::POST, &HeaderMap::new()));
        assert!(o.post_origin_ok(&Method::GET, &HeaderMap::new()));
    }
}
