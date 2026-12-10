//! The local web admin page (slice A: read-only + sign-in).
//!
//! Served by the gateway process itself when `[admin_ui] enabled = true`, on
//! `admin_ui.listen`, which MUST be a loopback address (refused at start otherwise, like
//! the ingress listeners). Plain server-rendered HTML, no scripts, no external assets —
//! works offline in any browser (Windows, Linux, Android).
//!
//! Protections (each pinned by `tests/admin_ui_*.rs`):
//! - loopback bind only ([`bind_if_enabled`]);
//! - `Host` must be the bound address, `localhost:<port>` or `127.0.0.1:<port>` — anything
//!   else is `403` (DNS-rebinding defence);
//! - POST: `Origin` (or, without it, `Referer`) must be ours, AND the form must carry the
//!   session's CSRF token (sign-in: a double-submit cookie token) — else `403`;
//! - sign-in with the admin PIN (factory default 2101; salted PBKDF2 hash once changed;
//!   5 wrong → 5 minutes lock; all audited, never the PIN);
//! - session cookie: random 256-bit, `HttpOnly`, `SameSite=Strict`, `Path=/`, 15-minute
//!   idle timeout;
//! - `X-Frame-Options: DENY`, a no-external-source CSP, `Cache-Control: no-store`;
//! - every value on a page goes through [`html::esc`]; no key password, key file or key
//!   path is ever read for a page.
//!
//! Reads only: the register state comes from THE status projection the JSON status route
//! serves ([`build_status`]); nothing here writes the ledger, takes a lease or calls DPS.
//!
//! [`build_status`]: crate::runtime::ingress::server::build_status

pub mod glossary;
pub mod html;
mod ledger;
mod pages;
mod paging;
pub mod pin;
pub mod security;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use sqlx::SqlitePool;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::config::{AdminUiCfg, BackupCfg};
use crate::runtime::bindings::RegistryHandle;
use crate::services::time_budget::{Clock, SystemClock};

/// Largest accepted form body — a PIN form is a few hundred bytes.
pub const MAX_BODY_BYTES: usize = 16 * 1024;

/// Why the admin page cannot be served.
#[derive(Debug, thiserror::Error)]
pub enum AdminUiBindError {
    #[error(
        "admin_ui.listen {0:?} is not an IP address with a port (hostnames are refused \
         fail-closed — use e.g. 127.0.0.1:8090)"
    )]
    Unparseable(String),
    #[error(
        "admin_ui.listen {0} is not a loopback address; the admin page is served on this \
         computer only (127.0.0.1 / ::1)"
    )]
    NonLoopback(SocketAddr),
    #[error("admin_ui.listen {addr}: {err}")]
    Bind {
        addr: SocketAddr,
        err: std::io::Error,
    },
}

/// Parse and check `admin_ui.listen`: an `IP:port` with a loopback IP.
pub fn loopback_addr(listen: &str) -> Result<SocketAddr, AdminUiBindError> {
    let addr: SocketAddr = listen
        .trim()
        .parse()
        .map_err(|_| AdminUiBindError::Unparseable(listen.to_string()))?;
    if !addr.ip().is_loopback() {
        return Err(AdminUiBindError::NonLoopback(addr));
    }
    Ok(addr)
}

/// Bind the admin page's listener when `[admin_ui] enabled = true`; `Ok(None)` when it is
/// disabled (nothing is bound). A non-loopback or unparseable address, or a failed bind, is
/// an error — the supervisor treats it as a start failure, like an ingress listener.
pub async fn bind_if_enabled(cfg: &AdminUiCfg) -> Result<Option<TcpListener>, AdminUiBindError> {
    if !cfg.enabled {
        return Ok(None);
    }
    let addr = loopback_addr(&cfg.listen)?;
    let socket = if addr.is_ipv4() {
        tokio::net::TcpSocket::new_v4()
    } else {
        tokio::net::TcpSocket::new_v6()
    }
    .map_err(|err| AdminUiBindError::Bind { addr, err })?;
    // Same reason as the ingress listeners: a restart racing a TIME_WAIT connection must
    // still re-bind the loopback port.
    socket
        .set_reuseaddr(true)
        .map_err(|err| AdminUiBindError::Bind { addr, err })?;
    socket
        .bind(addr)
        .map_err(|err| AdminUiBindError::Bind { addr, err })?;
    let listener = socket
        .listen(64)
        .map_err(|err| AdminUiBindError::Bind { addr, err })?;
    Ok(Some(listener))
}

/// What the admin page reads from, and its session store.
#[derive(Clone)]
pub struct AdminUiState {
    inner: Arc<Inner>,
}

struct Inner {
    main: SqlitePool,
    secure: SqlitePool,
    registry: Option<RegistryHandle>,
    origins: security::Origins,
    sessions: security::Sessions,
    /// One PIN entry at a time — the attempt counter cannot be raced and guessing is not
    /// parallelisable.
    pin_gate: tokio::sync::Mutex<()>,
    clock: Arc<dyn Clock>,
    kdf_iterations: u32,
    /// The backup settings, when the page should report on the backups.
    backup: Option<BackupCfg>,
}

impl AdminUiState {
    /// Report on the backups the supervisor's backup loop writes (`[backup]`). Call on a
    /// freshly built state (before it is cloned).
    pub fn with_backup(mut self, cfg: BackupCfg) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.backup = Some(cfg);
        }
        self
    }

    /// Production state for a listener bound at `bound`.
    pub fn new(
        main: SqlitePool,
        secure: SqlitePool,
        registry: Option<RegistryHandle>,
        bound: SocketAddr,
    ) -> Self {
        Self::with_clock(
            main,
            secure,
            registry,
            bound,
            Arc::new(SystemClock),
            pin::PRODUCTION_KDF_ITERATIONS,
        )
    }

    /// [`new`](Self::new) with an injected clock (session idle timeout, PIN lock) and KDF
    /// work factor — tests use a manual clock and a small factor.
    pub fn with_clock(
        main: SqlitePool,
        secure: SqlitePool,
        registry: Option<RegistryHandle>,
        bound: SocketAddr,
        clock: Arc<dyn Clock>,
        kdf_iterations: u32,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                main,
                secure,
                registry,
                origins: security::Origins::for_bound(bound),
                sessions: security::Sessions::default(),
                pin_gate: tokio::sync::Mutex::new(()),
                clock,
                kdf_iterations,
                backup: None,
            }),
        }
    }
}

/// The admin page's router (exposed so tests drive it without a socket).
pub fn router(state: AdminUiState) -> Router {
    Router::new()
        .route("/", get(pages::overview))
        .route("/kasa/:fn", get(pages::register))
        .route("/kasa/:fn/zminy", get(ledger::shifts))
        .route("/kasa/:fn/zmina/:shift", get(ledger::shift))
        .route("/kasa/:fn/chek/:doc", get(ledger::receipt))
        .route("/kasa/:fn/zvit", get(ledger::period))
        .route("/login", get(pages::login_form).post(pages::login_post))
        .route("/logout", axum::routing::post(pages::logout))
        .route("/pin", get(pages::pin_form).post(pages::pin_post))
        .route("/static/app.css", get(pages::css))
        .fallback(pages::not_found)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// Host check + POST origin check, then the security headers on whatever is answered.
async fn guard(State(state): State<AdminUiState>, req: Request, next: Next) -> Response {
    let origins = &state.inner.origins;
    let mut resp = if !origins.host_ok(req.headers()) {
        forbidden("Невідома адреса сторінки (Host). Відкрийте адмінку за адресою 127.0.0.1 або localhost.")
    } else if !origins.post_origin_ok(req.method(), req.headers()) {
        forbidden("Запит прийшов не зі сторінки адмінки.")
    } else {
        next.run(req).await
    };
    security::apply_headers(&mut resp);
    resp
}

/// A plain `403` page.
pub(crate) fn forbidden(reason: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Html(html::page(
            "Заборонено",
            None,
            None,
            &format!(
                "<div class=\"card\"><h1>Заборонено</h1><p>{}</p></div>",
                html::esc(reason)
            ),
        )),
    )
        .into_response()
}

/// Serve the admin page on an already-bound listener until the shutdown watch flips.
pub async fn serve(
    listener: TcpListener,
    state: AdminUiState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .map_err(|e| anyhow::anyhow!("admin UI serve error: {e}"))
}
