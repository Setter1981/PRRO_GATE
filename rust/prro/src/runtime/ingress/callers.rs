//! Who may call a register's listener: the ONE judge of a request ([`check`]), for all its routes,
//! before a byte of the body is looked at. A refused request mints nothing: no inbox row, no
//! document, no number.
//!
//! In this order:
//!
//! 1. **`Host`**, on a listener that asks for no key: it must name this computer. A web page can have
//!    its own name lead to this computer (DNS rebinding), and is then no foreign page to the
//!    browser; the name it was opened by still stands in `Host`. A listener that asks for a key does
//!    not judge it: whoever has the key may call by any name.
//! 2. **The browser's rules**, on every listener. A browser lets any page of the internet send a
//!    request to this computer. A page is known by its `Origin`, which it cannot change: only those
//!    the register lists may call, and they get the CORS answers a page needs. What a form on any
//!    page can send without asking first is refused by its `Content-Type`.
//! 3. **The caller's key**, where the listener's SETTINGS ask for one
//!    ([`ingress_callers::CallerSettings`]) or the connection came by a socket that answers on the
//!    network — never by the caller's address: a layer in front of the gateway makes every caller
//!    look local. No live key — nobody is served.
//!
//! The settings and the keys are read at every request: a revoked key ends at once.
//!
//! The answers a listener's front gives while no core serves (`super::fronts`) come before all this
//! and need no key: they touch nothing.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_METHOD, AUTHORIZATION, CONTENT_TYPE, HOST,
    ORIGIN, VARY, WWW_AUTHENTICATE,
};
use axum::http::{uri::Authority, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::db::repositories::ingress_callers;
use crate::runtime::seldom::Seldom;

use super::accept::Connection;
use super::server::adapter_error;

pub const CALLER_KEY_REQUIRED: &str = "CALLER_KEY_REQUIRED";
pub const CALLER_KEY_INVALID: &str = "CALLER_KEY_INVALID";
pub const ORIGIN_NOT_ALLOWED: &str = "ORIGIN_NOT_ALLOWED";
pub const HOST_NOT_ALLOWED: &str = "HOST_NOT_ALLOWED";
pub const CONTENT_TYPE_NOT_ALLOWED: &str = "CONTENT_TYPE_NOT_ALLOWED";

/// The audit row of a refused caller (Warning, entity `ingress_caller`, the register as its id).
pub const REFUSED_EVENT: &str = "INGRESS_CALLER_REFUSED";

/// One audit row per register, reason and caller's address in this time …
pub const SAID_ONCE_IN: Duration = Duration::from_secs(600);
/// … and no more than this many of a register's: a scan from many addresses must not fill the
/// ledger.
pub const SAID_AT_MOST: usize = 64;
/// One line of the program's log per listener and reason in this time, with the count of the others.
const LOGGED_ONCE_IN: Duration = Duration::from_secs(60);

/// How a key begins, so that a person sees what the text is.
const KEY_PREFIX: &str = "prro_";
/// What a refused request's body is let to bring before the answer, and for how long: an answer
/// written while the caller still sends is lost with the connection.
const REFUSED_BODY: (usize, Duration) = (64 * 1024, Duration::from_secs(2));

const SEC_FETCH_SITE: &str = "sec-fetch-site";
/// A browser's question whether a page may call an address of a private network, and the answer.
const ASK_PRIVATE_NETWORK: &str = "access-control-request-private-network";
const ALLOW_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-allow-private-network");

/// A new caller's key: 32 random bytes, by the generator of the control channel's key.
pub fn new_key() -> String {
    format!("{KEY_PREFIX}{}", crate::admin_ui::security::random_token())
}

/// What is stored of a key.
pub fn key_sha256(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Why a caller is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refusal {
    status: StatusCode,
    code: &'static str,
    message: &'static str,
}

const NO_KEY: Refusal = Refusal {
    status: StatusCode::UNAUTHORIZED,
    code: CALLER_KEY_REQUIRED,
    message: "this listener asks for a caller's key: Authorization: Bearer <key>",
};
const WRONG_KEY: Refusal = Refusal {
    status: StatusCode::UNAUTHORIZED,
    code: CALLER_KEY_INVALID,
    message: "the caller's key is not a live key of this register",
};
const FOREIGN_PAGE: Refusal = Refusal {
    status: StatusCode::FORBIDDEN,
    code: ORIGIN_NOT_ALLOWED,
    message: "a web page of this origin may not call this register: its origin is not listed",
};
const FOREIGN_HOST: Refusal = Refusal {
    status: StatusCode::FORBIDDEN,
    code: HOST_NOT_ALLOWED,
    message: "this listener is called as 127.0.0.1, localhost or [::1]; the header Host names \
              something else",
};
const FORM_TYPE: Refusal = Refusal {
    status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
    code: CONTENT_TYPE_NOT_ALLOWED,
    message: "this Content-Type is what a form on any web page can send: send application/json",
};

/// The judge of one register's listener. Cheap to clone; the clones share what was said.
#[derive(Clone)]
pub(super) struct Callers {
    pool: SqlitePool,
    fiscal_number: Arc<str>,
    said: Arc<Mutex<Said>>,
    logged: Arc<Mutex<Seldom<&'static str>>>,
}

impl Callers {
    pub(super) fn of(pool: SqlitePool, fiscal_number: &str) -> Self {
        Self {
            pool,
            fiscal_number: fiscal_number.into(),
            said: Arc::default(),
            logged: Arc::new(Mutex::new(Seldom::new(LOGGED_ONCE_IN))),
        }
    }

    /// The register's settings, and the hashes of its live keys when a key is asked for.
    async fn rules(&self, connection: Option<Connection>) -> sqlx::Result<Rules> {
        let settings = ingress_callers::settings(&self.pool, &self.fiscal_number).await?;
        // A socket on the network asks for a key also in the moment after the network was turned
        // off, until the socket itself is replaced.
        let asks = settings.asks_for_a_key() || connection.is_some_and(|c| c.on_network);
        let live_keys = if asks {
            Some(ingress_callers::live_key_hashes(&self.pool, &self.fiscal_number).await?)
        } else {
            None
        };
        Ok(Rules {
            allowed_origins: settings.allowed_origins,
            live_keys,
        })
    }

    /// One audit row, unless it was said already ([`Said`]). The key a caller sent is never in it.
    async fn say(&self, refusal: Refusal, peer: Option<IpAddr>, headers: &HeaderMap, path: &str) {
        let shown = |name: HeaderName| {
            headers.get(name).map(|v| {
                String::from_utf8_lossy(v.as_bytes())
                    .chars()
                    .take(200)
                    .collect()
            })
        };
        let host: Option<String> = shown(HOST);
        let origin: Option<String> = shown(ORIGIN);
        let peer = peer.map(|p| p.to_string());
        let now = Instant::now();
        let logged = self
            .logged
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .say(refusal.code, now);
        if let Some(suppressed) = logged {
            tracing::warn!(
                target: "prro::runtime::ingress",
                fiscal_number = %self.fiscal_number,
                code = refusal.code,
                peer = peer.as_deref().unwrap_or("-"),
                suppressed,
                "ingress: a caller was refused"
            );
        }
        let is_new = self.said.lock().unwrap_or_else(|p| p.into_inner()).is_new(
            refusal.code,
            peer.as_deref(),
            now,
        );
        if !is_new {
            return;
        }
        let payload = serde_json::json!({
            "code": refusal.code,
            "peer": peer,
            "path": path.chars().take(200).collect::<String>(),
            "host": host,
            "origin": origin,
        })
        .to_string();
        if let Err(e) = audit_log::append(
            &self.pool,
            "ingress_caller",
            &self.fiscal_number,
            REFUSED_EVENT,
            Severity::Warning,
            None,
            Some(&payload),
        )
        .await
        {
            tracing::error!(target: "prro::runtime::ingress", error = %e, "the refused caller was not written down");
        }
    }
}

/// Which refusals were written down, by reason and caller's address, and when.
#[derive(Default)]
pub(super) struct Said(HashMap<(&'static str, Option<String>), Instant>);

impl Said {
    pub(super) fn is_new(&mut self, code: &'static str, peer: Option<&str>, now: Instant) -> bool {
        self.0
            .retain(|_, at| now.saturating_duration_since(*at) < SAID_ONCE_IN);
        let this = (code, peer.map(str::to_string));
        if self.0.contains_key(&this) || self.0.len() >= SAID_AT_MOST {
            return false;
        }
        self.0.insert(this, now);
        true
    }
}

/// What the register asks of its callers now.
struct Rules {
    allowed_origins: Vec<String>,
    /// `None` — no key is asked for.
    live_keys: Option<Vec<String>>,
}

/// The layer of `server::router_accepting` (module docs).
pub(super) async fn check(
    State(callers): State<Callers>,
    request: Request,
    next: Next,
) -> Response {
    let connection = request.extensions().get::<Connection>().copied();
    let rules = match callers.rules(connection).await {
        Ok(rules) => rules,
        Err(e) => {
            tracing::error!(target: "prro::runtime::ingress", fiscal_number = %callers.fiscal_number, error = %e, "who may call was not read; the request is not served");
            return adapter_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                "the register's settings could not be read".to_string(),
            );
        }
    };
    let (page, verdict) = judge(&rules, request.method(), request.headers());
    let mut answer = match verdict {
        Verdict::Serve => next.run(request).await,
        Verdict::Preflight => preflight(request.uri().path(), request.headers()),
        Verdict::Refuse(refusal) => {
            let peer = connection.map(|c| c.peer.ip());
            let path = request.uri().path();
            callers.say(refusal, peer, request.headers(), path).await;
            refused(refusal, request).await
        }
    };
    if let Some(origin) = page {
        let headers = answer.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.append(VARY, HeaderValue::from_static("Origin"));
    }
    answer
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Serve,
    /// A browser asks for a page that may call what it may send.
    Preflight,
    Refuse(Refusal),
}

/// The decision, by the headers alone, in the order of the module docs; with the origin of the page
/// that may read the answer, whatever it is.
fn judge(rules: &Rules, method: &Method, headers: &HeaderMap) -> (Option<HeaderValue>, Verdict) {
    if rules.live_keys.is_none() && !host_is_this_computer(headers) {
        return (None, Verdict::Refuse(FOREIGN_HOST));
    }
    let page = match page(&rules.allowed_origins, headers) {
        Ok(page) => page,
        Err(refusal) => return (None, Verdict::Refuse(refusal)),
    };
    // Before the key: a browser asks without it.
    if page.is_some()
        && method == Method::OPTIONS
        && headers.contains_key(ACCESS_CONTROL_REQUEST_METHOD)
    {
        return (page, Verdict::Preflight);
    }
    if method == Method::POST && has_a_forms_type(headers) {
        return (page, Verdict::Refuse(FORM_TYPE));
    }
    let verdict = match &rules.live_keys {
        None => Verdict::Serve,
        Some(live) => match key(live, headers) {
            Ok(()) => Verdict::Serve,
            Err(refusal) => Verdict::Refuse(refusal),
        },
    };
    (page, verdict)
}

/// Whether `Host` names this computer. A request without one passes: a browser always sends it.
fn host_is_this_computer(headers: &HeaderMap) -> bool {
    headers.get_all(HOST).iter().all(|host| {
        host.to_str()
            .is_ok_and(|host| host.is_empty() || names_this_computer(host))
    })
}

fn names_this_computer(host: &str) -> bool {
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    if host.contains('@') {
        return false;
    }
    let name = authority.host();
    let address = name
        .strip_prefix('[')
        .and_then(|n| n.strip_suffix(']'))
        .unwrap_or(name);
    name.eq_ignore_ascii_case("localhost")
        || address.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The origin of the page the request comes from, if it comes from one that may call; `None` — from
/// a program. A browser names the page with every POST and with every request whose answer a page
/// of another site would read; one without `Origin` is told by `Sec-Fetch-Site`.
fn page(allowed: &[String], headers: &HeaderMap) -> Result<Option<HeaderValue>, Refusal> {
    let mut origins = headers.get_all(ORIGIN).iter();
    if let Some(origin) = origins.next() {
        let listed = origin
            .to_str()
            .ok()
            .and_then(|o| origin_form(o).ok())
            .is_some_and(|o| allowed.contains(&o));
        return if listed && origins.next().is_none() {
            Ok(Some(origin.clone()))
        } else {
            Err(FOREIGN_PAGE)
        };
    }
    let cross_site = headers
        .get_all(SEC_FETCH_SITE)
        .iter()
        .any(|site| site.as_bytes().eq_ignore_ascii_case(b"cross-site"));
    if cross_site {
        return Err(FOREIGN_PAGE);
    }
    Ok(None)
}

/// The types a form on a web page can send without the browser asking first.
const FORM_TYPES: [&str; 3] = [
    "text/plain",
    "application/x-www-form-urlencoded",
    "multipart/form-data",
];

fn has_a_forms_type(headers: &HeaderMap) -> bool {
    headers.get_all(CONTENT_TYPE).iter().any(|given| {
        let given = String::from_utf8_lossy(given.as_bytes());
        let kind = given.split(';').next().unwrap_or_default().trim();
        FORM_TYPES.iter().any(|f| kind.eq_ignore_ascii_case(f))
    })
}

/// Whether the request carries one of the `live` keys, given by their hashes.
fn key(live: &[String], headers: &HeaderMap) -> Result<(), Refusal> {
    let mut sent = headers.get_all(AUTHORIZATION).iter();
    let (Some(value), another) = (sent.next(), sent.next()) else {
        return Err(NO_KEY);
    };
    let bearer = |value: &HeaderValue| {
        let (scheme, key) = value.to_str().ok()?.split_once(' ')?;
        scheme
            .eq_ignore_ascii_case("bearer")
            .then(|| key.trim().to_string())
    };
    let Some(key) = bearer(value).filter(|key| !key.is_empty()) else {
        return Err(NO_KEY);
    };
    let sent = key_sha256(&key);
    // Every live key is compared, each in the same time.
    let known = live.iter().fold(false, |known, hash| {
        crate::admin_ui::pin::constant_time_eq(hash.as_bytes(), sent.as_bytes()) | known
    });
    if known && another.is_none() {
        Ok(())
    } else {
        Err(WRONG_KEY)
    }
}

/// What a page that may call may send to `path`.
fn preflight(path: &str, asked: &HeaderMap) -> Response {
    let mut answer = StatusCode::NO_CONTENT.into_response();
    let headers = answer.headers_mut();
    let fixed = HeaderValue::from_static;
    let method = if path.starts_with("/v1/ingress/") {
        "POST"
    } else {
        "GET"
    };
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS, fixed(method));
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        fixed("authorization, content-type"),
    );
    headers.insert(ACCESS_CONTROL_MAX_AGE, fixed("600"));
    if asked.get(ASK_PRIVATE_NETWORK).is_some_and(|v| v == "true") {
        headers.insert(ALLOW_PRIVATE_NETWORK, fixed("true"));
    }
    answer
}

async fn refused(refusal: Refusal, request: Request) -> Response {
    let (most, within) = REFUSED_BODY;
    // What is read is thrown away, and a body too long or too slow changes nothing in the answer.
    let _ = tokio::time::timeout(within, axum::body::to_bytes(request.into_body(), most)).await;
    let mut answer = adapter_error(refusal.status, refusal.code, refusal.message.to_string());
    if refusal.status == StatusCode::UNAUTHORIZED {
        answer
            .headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    answer
}

/// An origin — `scheme://host[:port]`, nothing else — as browsers write it: scheme and host in lower
/// case, a scheme's usual port left out. `Err` says what is wrong with it. (The rules of the print
/// service's `origins.rs`, but for its `*`: here every page is listed by itself.)
pub fn origin_form(origin: &str) -> Result<String, &'static str> {
    const SHAPE: &str = "it must be scheme://host or scheme://host:port";
    const HOST: &str = "its host must be a name or an address (a name with other than Latin \
                        letters: as the browser sends it, \"xn--…\")";
    let (scheme, rest) = origin.split_once("://").ok_or(SHAPE)?;
    let scheme = scheme.to_ascii_lowercase();
    let mut letters = scheme.chars();
    if !letters.next().is_some_and(|c| c.is_ascii_lowercase())
        || !letters.all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return Err(SHAPE);
    }
    if rest.contains('*') {
        return Err("there are no patterns, only whole origins");
    }
    if rest.contains(['/', '?', '#']) {
        return Err("it must end with the host or the port, without a path or a \"/\"");
    }
    // An IPv6 address has colons of its own, inside its brackets.
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, Some(port)),
        _ => (rest, None),
    };
    let of_a_name = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
    let host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => {
            let v6: Ipv6Addr = v6.parse().map_err(|_| "its IPv6 address is wrong")?;
            format!("[{v6}]")
        }
        None if !host.is_empty() && host.chars().all(of_a_name) => host.to_ascii_lowercase(),
        None => return Err(HOST),
    };
    let port = match port {
        Some(p) => match p.parse::<u16>() {
            Ok(n) if n != 0 && p.bytes().all(|b| b.is_ascii_digit()) => Some(n),
            _ => return Err("its port is not one of 1 to 65535"),
        },
        None => None,
    };
    let usual = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    Ok(match port.filter(|_| port != usual) {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One row per reason and address in [`SAID_ONCE_IN`], [`SAID_AT_MOST`] in all; both begin again
    /// once that time is over.
    #[test]
    fn a_refusal_is_written_down_once_in_a_while_and_a_scan_does_not_fill_the_ledger() {
        let mut said = Said::default();
        let start = Instant::now();
        assert!(said.is_new(CALLER_KEY_REQUIRED, Some("192.0.2.1"), start));
        assert!(!said.is_new(CALLER_KEY_REQUIRED, Some("192.0.2.1"), start));
        assert!(said.is_new(CALLER_KEY_INVALID, Some("192.0.2.1"), start));
        assert!(said.is_new(CALLER_KEY_REQUIRED, Some("192.0.2.2"), start));
        let almost = start + SAID_ONCE_IN - Duration::from_millis(1);
        assert!(!said.is_new(CALLER_KEY_REQUIRED, Some("192.0.2.1"), almost));
        let later = start + SAID_ONCE_IN;
        assert!(said.is_new(CALLER_KEY_REQUIRED, Some("192.0.2.1"), later));

        let written = (0..1000)
            .filter(|n| said.is_new(CALLER_KEY_REQUIRED, Some(&format!("198.51.100.{n}")), later))
            .count();
        assert_eq!(written, SAID_AT_MOST - 1);
        let again = later + SAID_ONCE_IN;
        assert!(said.is_new(CALLER_KEY_REQUIRED, Some("203.0.113.1"), again));
    }

    #[test]
    fn an_origin_has_one_form_and_what_is_not_one_has_none() {
        for (origin, want) in [
            ("https://shop.example", "https://shop.example"),
            ("HTTPS://Shop.Example:443", "https://shop.example"),
            ("http://shop.example:80", "http://shop.example"),
            ("http://shop.example:443", "http://shop.example:443"),
            ("http://[2001:DB8::0:1]:8080", "http://[2001:db8::1]:8080"),
        ] {
            assert_eq!(origin_form(origin).as_deref(), Ok(want), "{origin}");
        }
        for wrong in [
            "",
            "*",
            "null",
            "shop.example",
            "https://",
            "https://shop.example/",
            "https://shop.example/till",
            "https://shop.example?x",
            "https://*.shop.example",
            "https://user@shop.example",
            "https://shop.example:0",
            "https://shop.example:+80",
            "https://shop.example:65536",
            "http://[::1",
            "https://крамниця.example",
        ] {
            assert!(origin_form(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn a_host_names_this_computer_or_it_does_not() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:18080",
            "localhost",
            "LOCALHOST:18080",
            "[::1]",
            "[::1]:18080",
        ] {
            assert!(names_this_computer(host), "{host}");
        }
        for host in [
            "gateway",
            "gateway:18080",
            "192.0.2.7:18080",
            "localhost.shop.example",
            "127.0.0.1.shop.example",
            "0.0.0.0:18080",
            "shop.example@127.0.0.1",
            "[2001:db8::1]:18080",
            "a b",
        ] {
            assert!(!names_this_computer(host), "{host}");
        }
    }
}
