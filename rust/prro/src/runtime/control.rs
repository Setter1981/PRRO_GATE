//! The service's control channel — how `prro admin <ledger command>` works while the service
//! runs (`[control]`, on by default).
//!
//! A command that changes the ledger must not write the database beside a running service
//! (invariant #2: one register, one writer). So while the service runs, the command sends its
//! request here and the SERVICE runs it — through the same [`ActionRunner`] the admin page
//! uses, under the register's write lease — and the command prints the answer
//! ([`crate::operator_actions`]).
//!
//! The protocol: `POST /v1/action`, body = an [`ActionRequest`] as JSON (≤ [`MAX_BODY_BYTES`]),
//! the key in the [`KEY_HEADER`] header; the answer is an [`ActionReport`] as JSON — what the
//! command prints and its exit code. Refusals: `401` (no key / wrong key), `403` (a request
//! with an `Origin` header — a browser), `400` (not a request), `413` (too large), `404`.
//!
//! Protections (pinned by `tests/control_channel.rs`):
//! - loopback bind only ([`bind_if_enabled`] refuses any other address — the service does not
//!   start); `127.0.0.1:0` (the default) lets the system choose the port;
//! - at every start a fresh random 256-bit key, written with the port next to the database
//!   ([`key_file_path`], `<db>.control`) — on Unix readable by the service's own user only
//!   (`0600`); on Windows the file inherits the permissions of the database's folder, which must
//!   be the service's own. Whoever can read it can already write the database itself; the key
//!   adds no new power. The file is removed when the service stops cleanly; a file left by a
//!   crash holds a dead key (the next start replaces it);
//! - the key is compared in constant time; it travels in a header, never in a cookie, so a
//!   browser cannot be made to send it (no CSRF surface), and a request carrying `Origin` is
//!   refused outright;
//! - the body is capped and must arrive within [`BODY_TIMEOUT`]; the whole request is bounded by
//!   [`REQUEST_TIMEOUT`] — the action itself runs in its own task and is never cut short;
//! - every call is audited: a run action as `OPERATOR_ACTION` (actor: the command line's —
//!   none), a refusal as `CONTROL_CHANNEL_REFUSED` (never the key that was sent) — one row per
//!   reason in [`REFUSED_ONCE_IN`], `suppressed` counting the others.

use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::config::ControlCfg;
use crate::operator_actions::{self, ActionReport, ActionRequest, ActionRunner, Entry};

use super::seldom::Seldom;

/// The header that carries the key.
pub const KEY_HEADER: &str = "x-prro-control-key";
/// The one route.
pub const ACTION_PATH: &str = "/v1/action";
/// Largest accepted request body.
pub const MAX_BODY_BYTES: usize = 8 * 1024;
/// How long the body may take to arrive.
pub const BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one request may take, waiting for the register's lease and the tax service
/// included. On expiry the caller gets `408`; the action itself finishes in its own task.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
/// The audit event of a refused call.
pub const REFUSED_EVENT: &str = "CONTROL_CHANNEL_REFUSED";
/// One audit row per reason of a refusal in this time: any program of this computer can call the
/// channel without the key, as often as it likes.
pub const REFUSED_ONCE_IN: Duration = Duration::from_secs(60);

const KEY_FILE_SUFFIX: &str = ".control";

/// Where the running service's channel address and key are written: `<db>.control`.
pub fn key_file_path(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_owned();
    s.push(KEY_FILE_SUFFIX);
    s.into()
}

/// The key file's contents.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyFile {
    /// The address the channel listens on (`127.0.0.1:<port>`).
    pub listen: String,
    /// The key (64 hex characters).
    pub key: String,
    /// The service's process id (for a person reading the file).
    pub pid: u32,
}

/// Why the control channel cannot be opened (the service does not start).
#[derive(Debug, thiserror::Error)]
pub enum ControlBindError {
    #[error("control.listen {0:?} is not an IP address with a port (e.g. 127.0.0.1:0)")]
    Unparseable(String),
    #[error(
        "control.listen {0} is not a loopback address; the control channel is reachable from \
         this computer only (127.0.0.1 / ::1)"
    )]
    NonLoopback(SocketAddr),
    #[error("control.listen {addr}: {err}")]
    Bind {
        addr: SocketAddr,
        err: std::io::Error,
    },
}

/// Parse and check `control.listen`: an `IP:port` with a loopback IP.
pub fn loopback_addr(listen: &str) -> Result<SocketAddr, ControlBindError> {
    let addr: SocketAddr = listen
        .trim()
        .parse()
        .map_err(|_| ControlBindError::Unparseable(listen.to_string()))?;
    if !addr.ip().is_loopback() {
        return Err(ControlBindError::NonLoopback(addr));
    }
    Ok(addr)
}

/// Bind the channel when `[control] enabled = true` (the default); `Ok(None)` when disabled.
pub async fn bind_if_enabled(cfg: &ControlCfg) -> Result<Option<TcpListener>, ControlBindError> {
    if !cfg.enabled {
        return Ok(None);
    }
    let addr = loopback_addr(&cfg.listen)?;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|err| ControlBindError::Bind { addr, err })?;
    Ok(Some(listener))
}

/// The key file of the running channel; removed when dropped (the service stops).
#[derive(Debug)]
pub struct PublishedKey {
    path: PathBuf,
    key: String,
}

impl PublishedKey {
    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PublishedKey {
    fn drop(&mut self) {
        // Only our own file: never a key another start wrote since.
        let ours = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str::<KeyFile>(&t).ok())
            .is_some_and(|k| k.key == self.key);
        if ours {
            if let Err(e) = std::fs::remove_file(&self.path) {
                tracing::warn!(
                    target: "prro::runtime::control",
                    path = %self.path.display(),
                    error = %e,
                    "could not remove the control key file"
                );
            }
        }
    }
}

/// Write a fresh key and `bound` next to the database (owner-only on Unix; written to a
/// temporary file first and renamed, so a reader never sees half a file).
pub fn publish_key(db_path: &Path, bound: SocketAddr) -> std::io::Result<PublishedKey> {
    let key = crate::admin_ui::security::random_token();
    let path = key_file_path(db_path);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let body = serde_json::to_vec(&KeyFile {
        listen: bound.to_string(),
        key: key.clone(),
        pid: std::process::id(),
    })
    .map_err(std::io::Error::other)?;
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(PublishedKey { path, key })
}

/// What the channel serves with.
#[derive(Clone)]
pub struct ControlState {
    runner: Arc<ActionRunner>,
    key: Arc<str>,
    pool: SqlitePool,
    updates: Option<Arc<crate::update::controller::UpdateController>>,
    refusals: Arc<Mutex<Seldom<&'static str>>>,
}

impl ControlState {
    /// `key` — the published key; `pool` — where refusals are audited.
    pub fn new(runner: Arc<ActionRunner>, key: &str, pool: SqlitePool) -> Self {
        Self {
            runner,
            key: Arc::from(key),
            pool,
            updates: None,
            refusals: Arc::new(Mutex::new(Seldom::new(REFUSED_ONCE_IN))),
        }
    }

    /// Answer `prro admin update …` ([`UPDATE_PATH`]) through the service's update controller.
    pub fn with_updates(
        mut self,
        updates: Option<Arc<crate::update::controller::UpdateController>>,
    ) -> Self {
        self.updates = updates;
        self
    }
}

/// The route of `prro admin update status | check | install`: body
/// `{"command":"status"|"check"|"install"}`, the same key; the answer is an [`ActionReport`].
pub const UPDATE_PATH: &str = "/v1/update";

/// The channel's router (exposed so tests drive it without a socket).
pub fn router(state: ControlState) -> Router {
    use tower_http::timeout::{RequestBodyTimeoutLayer, TimeoutLayer};
    Router::new()
        .route(ACTION_PATH, post(action))
        .route(UPDATE_PATH, post(update))
        .fallback(unknown)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(RequestBodyTimeoutLayer::new(BODY_TIMEOUT))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .with_state(state)
}

/// Serve on an already-bound listener until the shutdown watch flips; the key file is removed
/// when this returns (or is dropped).
pub async fn serve(
    listener: TcpListener,
    state: ControlState,
    published: PublishedKey,
    mut shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let result = axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    drop(published);
    result.map_err(|e| anyhow::anyhow!("control channel serve error: {e}"))
}

fn plain(status: StatusCode, text: &str) -> Response {
    (status, text.to_string()).into_response()
}

/// Refuse and audit (never the key that was sent), once in [`REFUSED_ONCE_IN`] per reason.
async fn refuse(
    st: &ControlState,
    status: StatusCode,
    reason: &'static str,
    path: &str,
) -> Response {
    let said = st
        .refusals
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .say(reason, Instant::now());
    let Some(suppressed) = said else {
        return plain(status, reason);
    };
    let payload = serde_json::json!({ "reason": reason, "path": path, "status": status.as_u16(),
                                      "suppressed": suppressed });
    if let Err(e) = crate::db::repositories::audit_log::append(
        &st.pool,
        "control_channel",
        "loopback",
        REFUSED_EVENT,
        crate::db::models::enums::Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::error!(target: "prro::runtime::control", error = %e, "could not audit a refusal");
    }
    plain(status, reason)
}

async fn unknown(State(st): State<ControlState>, uri: Uri) -> Response {
    refuse(&st, StatusCode::NOT_FOUND, "unknown path", uri.path()).await
}

/// The checks every route makes before it reads a request: no browser, the right key, a
/// readable body. `Err` — the refusal, already audited.
async fn admitted(
    st: &ControlState,
    headers: &HeaderMap,
    body: Result<Bytes, BytesRejection>,
    path: &str,
) -> Result<Bytes, Response> {
    if headers.contains_key(header::ORIGIN) {
        return Err(refuse(
            st,
            StatusCode::FORBIDDEN,
            "a browser request (Origin header)",
            path,
        )
        .await);
    }
    let Some(given) = headers.get(KEY_HEADER) else {
        return Err(refuse(st, StatusCode::UNAUTHORIZED, "no key", path).await);
    };
    if !crate::admin_ui::pin::constant_time_eq(given.as_bytes(), st.key.as_bytes()) {
        return Err(refuse(st, StatusCode::UNAUTHORIZED, "wrong key", path).await);
    }
    match body {
        Ok(b) => Ok(b),
        Err(rejection) => {
            let status = rejection.status();
            Err(refuse(st, status, "the request body could not be read", path).await)
        }
    }
}

/// `POST /v1/update` — `prro admin update status | check | install`, answered by the
/// service's update controller (`update::controller::answer`).
async fn update(
    State(st): State<ControlState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match admitted(&st, &headers, body, UPDATE_PATH).await {
        Ok(b) => b,
        Err(refused) => return refused,
    };
    let request = match crate::update::controller::UpdateRequest::from_body(&body) {
        Some(r) => r,
        None => {
            return refuse(
                &st,
                StatusCode::BAD_REQUEST,
                "not an update request",
                UPDATE_PATH,
            )
            .await
        }
    };
    let answer = match &st.updates {
        Some(updates) => crate::update::controller::answer(updates, request).await,
        None => ActionReport {
            exit_code: 69,
            stdout: Vec::new(),
            stderr: vec![format!(
                "prro admin {}: this service runs without its update controller",
                request.command()
            )],
        },
    };
    Json(answer).into_response()
}

/// `POST /v1/action`.
async fn action(
    State(st): State<ControlState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match admitted(&st, &headers, body, ACTION_PATH).await {
        Ok(b) => b,
        Err(refused) => return refused,
    };
    let request: ActionRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return refuse(
                &st,
                StatusCode::BAD_REQUEST,
                "not an action request",
                ACTION_PATH,
            )
            .await
        }
    };
    let command = request.command();
    let answer: ActionReport = match request.parse() {
        Err(message) => {
            let r = ActionReport::usage(command, &message);
            operator_actions::record_call(
                &st.pool,
                Entry::ControlChannel,
                command,
                request.fiscal_number(),
                r.exit_code,
            )
            .await;
            r
        }
        Ok(action) => {
            let result = st
                .runner
                .run_in_service(action, Entry::ControlChannel)
                .await;
            operator_actions::report(command, &result)
        }
    };
    Json(answer).into_response()
}

// ───────────────────────────── the command line's side ─────────────────────────────

/// How long the command line waits for the service's answer.
pub const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(660);

/// Why the command line could not get an answer from the running service.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error(
        "no key file at {0} — the service runs without a control channel ([control] enabled = \
         false) or is still starting"
    )]
    NoKeyFile(PathBuf),
    #[error("the key file {path} could not be read: {reason}")]
    KeyFile { path: PathBuf, reason: String },
    #[error("the key file names {0}, which is not a loopback address — refused")]
    NotLoopback(String),
    #[error("the service refused the request (HTTP {status}: {body})")]
    Refused { status: u16, body: String },
    #[error("no connection to the service's control channel: {0}")]
    Transport(String),
    #[error("the request reached the service, but its answer did not come back: {0}")]
    AnswerLost(String),
    #[error("the service's answer could not be read: {0}")]
    BadAnswer(String),
}

impl CallError {
    /// The request may have reached the service and the action may have been done: the
    /// answer was lost (a read failure, the request's time ran out, an unreadable answer).
    /// Every other error is known to have changed nothing.
    pub fn maybe_done(&self) -> bool {
        matches!(self, CallError::AnswerLost(_) | CallError::BadAnswer(_))
            || matches!(self, CallError::Refused { status, .. } if *status == 408)
    }
}

/// Send `request` to the service that serves `db_path` and return its answer.
pub async fn call(db_path: &Path, request: &ActionRequest) -> Result<ActionReport, CallError> {
    let body = serde_json::to_string(request).map_err(|e| CallError::BadAnswer(e.to_string()))?;
    call_at(db_path, ACTION_PATH, body).await
}

/// Send an update command (`prro admin update …`) to the running service.
pub async fn call_update(
    db_path: &Path,
    request: crate::update::controller::UpdateRequest,
) -> Result<ActionReport, CallError> {
    let body = serde_json::to_string(&request).map_err(|e| CallError::BadAnswer(e.to_string()))?;
    call_at(db_path, UPDATE_PATH, body).await
}

async fn call_at(db_path: &Path, route: &str, body: String) -> Result<ActionReport, CallError> {
    let path = key_file_path(db_path);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(CallError::NoKeyFile(path));
        }
        Err(e) => {
            return Err(CallError::KeyFile {
                path,
                reason: e.to_string(),
            })
        }
    };
    let key_file: KeyFile = serde_json::from_str(&text).map_err(|e| CallError::KeyFile {
        path: path.clone(),
        reason: e.to_string(),
    })?;
    let addr: SocketAddr = key_file
        .listen
        .parse()
        .map_err(|_| CallError::NotLoopback(key_file.listen.clone()))?;
    if !addr.ip().is_loopback() {
        return Err(CallError::NotLoopback(key_file.listen));
    }
    let url = format!("http://{addr}{route}");
    let key = key_file.key;
    tokio::task::spawn_blocking(move || {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_write(Duration::from_secs(10))
            .timeout_read(CLIENT_READ_TIMEOUT)
            .build();
        match agent
            .post(&url)
            .set(KEY_HEADER, &key)
            .set("Content-Type", "application/json")
            .send_string(&body)
        {
            Ok(resp) => {
                let text = resp
                    .into_string()
                    .map_err(|e| CallError::BadAnswer(e.to_string()))?;
                serde_json::from_str::<ActionReport>(&text)
                    .map_err(|e| CallError::BadAnswer(e.to_string()))
            }
            Err(ureq::Error::Status(status, resp)) => Err(CallError::Refused {
                status,
                body: resp.into_string().unwrap_or_default(),
            }),
            // Not connected: the request never left. Anything else may have reached the
            // service — the action may have been done.
            Err(ureq::Error::Transport(t)) if t.kind() == ureq::ErrorKind::ConnectionFailed => {
                Err(CallError::Transport(t.to_string()))
            }
            Err(ureq::Error::Transport(t)) => Err(CallError::AnswerLost(t.to_string())),
        }
    })
    .await
    .map_err(|e| CallError::Transport(format!("the call stopped: {e}")))?
}
