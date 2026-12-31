//! The local web admin page (slice A: read-only + sign-in).
//!
//! Served by the gateway process itself when `[admin_ui] enabled = true`, on
//! `admin_ui.listen`, which MUST be a loopback address (refused at start otherwise, like
//! the ingress listeners). Plain server-rendered HTML, no scripts (the print page's two fixed
//! files excepted, [`print`]), no external assets —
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
//!   path is ever put on a page ("Заповнити з ДПС" opens a cashier's key to ask the tax
//!   service, [`dps_fill`] — the key is chosen by its cashier, never shown).
//!
//! **Operator actions (slice D)** — the ledger-changing actions of `prro admin`
//! (`reset-stop-mode`, `recheck-tip`, `recheck-document`, `check-held`, `resolve-operator-pending`, `go-offline`,
//! `go-online`, `request-offline-codes`, `adopt-register`) on the register's "Обслуговування" page
//! ([`maintenance`]): run by the service's own [`crate::operator_actions::ActionRunner`] — the
//! one its control channel runs the command line's requests with — under the register's write
//! lease, actor [`AUDIT_ACTOR`]; every button first shows what will happen and changes nothing.
//!
//! The register state comes from THE status projection the JSON status route serves
//! ([`build_status`]); nothing here writes the ledger, takes a lease or calls DPS.
//!
//! **Settings (slice C)** — a register, a cashier, a register's tax groups, payment forms,
//! offline settings and flags — are changed through the SAME library functions the
//! `prro admin` commands call (`admin_w4_z0::*_by`, `admin::register_operator`), with their
//! checks, refusals and audit rows; the rows carry [`AUDIT_ACTOR`] in their actor column.
//! Each change holds the settings lock (`<db>.admin.lock`) so it never interleaves with a
//! settings command run beside the service. A cashier's key password and an uploaded key
//! file pass through once: never logged, never in an audit payload, never put back on a
//! page. The gateway's own config is shown, never changed ([`gateway`]). Who may call a register's
//! listener — «Доступ з мережі» ([`network`]) — is changed the same way; a caller's new key is shown
//! once, on the answer to the form that made it.
//!
//! **Printing (receipt printing slice B1)** — "Друк" ([`print`]): a document, the X report or a
//! period report as a standalone print-ready page, laid out by the print block's own mapping
//! (`services::printable`); the only page with scripts — two fixed same-origin files under
//! [`security::PRINT_CSP`]. The register's print settings are changed on its settings page.
//!
//! **Cash console (slice B)** — "Каса-консоль" ([`console`]): a cashier issues documents by
//! hand when the point-of-sale program hangs. Each form builds the wire command 1C sends and
//! hands it to the ingress core (`handle_command`) with the service's ONE write path
//! ([`AdminUiState::with_console`]) — idempotency, cashier rules and offline work are the write
//! path's; every POST also carries the chosen cashier's PIN.
//!
//! **Diagnostics** — "Діагностика" ([`diagnostics`]): one plain text a technician reads out to
//! support, assembled from what the pages above already read (no secret, no key path, no
//! receipt content), and "Перевірити зв'язок з ДПС": the READ-ONLY live checks of
//! `prro doctor --live`, run by the service's [`crate::operator_actions::ActionRunner`] under the
//! register's write lease ([`crate::services::dps_probe`]).
//!
//! [`build_status`]: crate::runtime::ingress::server::build_status

mod cashier;
mod console;
mod diagnostics;
mod dps_fill;
mod forms;
mod gateway;
pub mod glossary;
pub mod html;
mod ledger;
mod maintenance;
mod network;
mod new_register;
mod pages;
mod paging;
pub mod pin;
pub use crate::config::shown_address;
pub mod print;
mod problems;
pub mod security;
mod settings;
mod telemetry;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use sqlx::SqlitePool;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::config::{AdminUiCfg, AppConfig, BackupCfg};
use crate::crypto::CryptoProvider;
use crate::runtime::bindings::{OperatorKeyLoader, RegistryHandle};
use crate::services::time_budget::{Clock, SystemClock};

/// Largest accepted form body — a PIN form is a few hundred bytes.
pub const MAX_BODY_BYTES: usize = 16 * 1024;
/// Largest key file the cashier form takes (real ones are a few KiB).
pub const MAX_KEY_BYTES: usize = 64 * 1024;
/// Largest body of the cashier form: the key file plus the other fields.
pub const MAX_UPLOAD_BODY_BYTES: usize = MAX_KEY_BYTES * 2;

/// Who the admin page's audit rows name in their actor column.
pub const AUDIT_ACTOR: &str = "admin_ui";

/// What the admin page needs to CHANGE settings: the config the service runs with (its
/// listeners, its database path for the settings lock — and the "Шлюз" page shows it),
/// the folder uploaded keys go to, and the key loader and crypto provider
/// `prro admin add-operator` uses.
#[derive(Clone)]
pub struct AdminSettings {
    pub config: AppConfig,
    pub keys_dir: std::path::PathBuf,
    pub loader: Arc<dyn OperatorKeyLoader>,
    pub provider: Arc<dyn CryptoProvider>,
}

impl AdminSettings {
    /// What the service runs with: the loader and provider of `add-operator`, the keys
    /// folder from [`keys_dir_for`].
    pub fn production(config: AppConfig) -> Self {
        Self {
            keys_dir: keys_dir_for(&config),
            config,
            loader: Arc::new(crate::runtime::key_loader::JksOperatorKeyLoader),
            provider: Arc::new(crate::crypto::InProcessProvider::new()),
        }
    }
}

/// Where a key file uploaded on the admin page is kept: `[admin_ui] keys_dir` when set,
/// else a `keys` folder beside the secure database (the one that holds the operators).
pub fn keys_dir_for(cfg: &AppConfig) -> std::path::PathBuf {
    if let Some(dir) = cfg.admin_ui.keys_dir.as_ref() {
        return dir.clone();
    }
    cfg.database
        .secure_db_path
        .parent()
        .map(|p| p.join("keys"))
        .unwrap_or_else(|| std::path::PathBuf::from("keys"))
}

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
    /// What changing settings needs; `None` — the settings pages say they are unavailable.
    settings: Option<AdminSettings>,
    /// One settings change of this page at a time (the settings lock is a file lock: a
    /// second change of the same process would otherwise be refused by it).
    settings_gate: tokio::sync::Mutex<()>,
    /// The operator actions that change the ledger, run by the service
    /// (`operator_actions`); `None` — the "Обслуговування" page shows the state only.
    actions: Option<Arc<crate::operator_actions::ActionRunner>>,
    /// The service's self-update controller (`update::controller`); `None` — the gateway
    /// page shows no update block.
    updates: Option<Arc<crate::update::controller::UpdateController>>,
    /// The service's ONE write path, for the cash console ([`console`]); `None` — the console
    /// says it is unavailable.
    console: Option<Arc<dyn crate::runtime::ingress::seam::WritePathEntry>>,
    /// The PC-clock check's verdict (`runtime::clock_check`), for the overview's banner;
    /// `None` — the check does not run with this page.
    clock_check: Option<crate::runtime::clock_check::ClockCheck>,
    /// Telemetry: the consent switch and "Що надсилається"; `None` — not offered.
    telemetry: Option<crate::telemetry::TelemetryHandle>,
    /// The service's page-made listeners (`runtime::page_listeners`): one made or changed here
    /// is served at once; `None` — it is only saved, as the command line does.
    page_listeners: Option<crate::runtime::page_listeners::PageListeners>,
    /// When this state was built — at the service's start (the diagnostics report's uptime).
    started_at: chrono::DateTime<chrono::Utc>,
    /// The longest "Перевірити зв'язок з ДПС" may take ([`crate::services::dps_probe`]).
    probe_timeout: std::time::Duration,
    /// The last live check of each register and the cooldown ([`diagnostics`]).
    probes: std::sync::Mutex<diagnostics::Probes>,
    /// «Нова каса»'s pending drafts, in memory only ([`new_register`]).
    drafts: Arc<new_register::Drafts>,
}

impl AdminUiState {
    /// Show the self-update on the gateway page, with its "install now" button, through the
    /// service's own controller (the one the control channel answers `prro admin update`
    /// with). Call on a freshly built state.
    pub fn with_updates(
        mut self,
        updates: Option<Arc<crate::update::controller::UpdateController>>,
    ) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.updates = updates;
        }
        self
    }

    /// Give "Перевірити зв'язок з ДПС" another time limit (tests). Call on a freshly built
    /// state.
    pub fn with_probe_timeout(mut self, timeout: std::time::Duration) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.probe_timeout = timeout;
        }
        self
    }

    /// Show the PC-clock check's verdict (`runtime::clock_check`) on the overview. Call on a
    /// freshly built state.
    pub fn with_clock_check(mut self, check: crate::runtime::clock_check::ClockCheck) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.clock_check = Some(check);
        }
        self
    }

    pub(crate) fn updates(&self) -> Option<&Arc<crate::update::controller::UpdateController>> {
        self.inner.updates.as_ref()
    }

    /// Offer the telemetry switch and "Що надсилається" (`telemetry`). Call on a freshly
    /// built state.
    pub fn with_telemetry(mut self, handle: crate::telemetry::TelemetryHandle) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.telemetry = Some(handle);
        }
        self
    }

    /// Serve the listeners made on this page at once, through the service's own. Call on a
    /// freshly built state.
    pub fn with_page_listeners(
        mut self,
        listeners: crate::runtime::page_listeners::PageListeners,
    ) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.page_listeners = Some(listeners);
        }
        self
    }

    /// Let the cash console ("Каса-консоль") issue documents through the service's ONE write
    /// path — the very one its REST ingress listeners hand 1C's requests to. Call on a freshly
    /// built state.
    pub fn with_console(
        mut self,
        write_path: Arc<dyn crate::runtime::ingress::seam::WritePathEntry>,
    ) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.console = Some(write_path);
        }
        self
    }

    /// Let the page run the operator actions that change the ledger, through the service's
    /// own runner (the one its control channel uses). Call on a freshly built state.
    pub fn with_actions(mut self, runner: Arc<crate::operator_actions::ActionRunner>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.actions = Some(runner);
        }
        self
    }

    /// Let the page change settings ([`AdminSettings`]). Call on a freshly built state
    /// (before it is cloned).
    pub fn with_settings(mut self, settings: AdminSettings) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.settings = Some(settings);
        }
        self
    }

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
        let started_at = clock.now_utc();
        Self {
            inner: Arc::new(Inner {
                started_at,
                probe_timeout: crate::services::dps_probe::PROBE_TIMEOUT,
                probes: std::sync::Mutex::new(diagnostics::Probes::default()),
                drafts: Arc::new(new_register::Drafts::new(clock.clone())),
                main,
                secure,
                registry,
                origins: security::Origins::for_bound(bound),
                sessions: security::Sessions::default(),
                pin_gate: tokio::sync::Mutex::new(()),
                clock,
                kdf_iterations,
                backup: None,
                settings: None,
                settings_gate: tokio::sync::Mutex::new(()),
                actions: None,
                updates: None,
                console: None,
                clock_check: None,
                telemetry: None,
                page_listeners: None,
            }),
        }
    }
}

/// The admin page's router (exposed so tests drive it without a socket).
pub fn router(state: AdminUiState) -> Router {
    use axum::routing::post;
    Router::new()
        .route("/", get(pages::overview))
        .route("/shliuz", get(gateway::page))
        .route("/shliuz/onovlennia", post(gateway::install_update))
        .route(
            "/shliuz/onovlennia/povtor",
            post(gateway::retry_failed_update),
        )
        .route(gateway::AUTO_INSTALL_PATH, post(gateway::set_auto_install))
        .route(gateway::CHANNEL_PATH, post(gateway::set_channel))
        .route("/problemy", get(problems::page))
        .route("/problemy/povidomyty", post(telemetry::user_report))
        .route("/shliuz/telemetriia", post(telemetry::post))
        .route("/shliuz/shcho-nadsylaietsia", get(telemetry::what_is_sent))
        .route("/problemy/:id/perehlianuto", post(problems::acknowledge))
        .route(
            "/nova-kasa",
            get(settings::new_register_form).post(settings::new_register_post),
        )
        .route("/nova-kasa/z-dps", post(dps_fill::list_post))
        .route("/nova-kasa/z-dps/obraty", post(dps_fill::pick_post))
        .route(
            "/nova-kasa/klyuch",
            get(new_register::key_page)
                .post(new_register::key_post)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/nova-kasa/kasa",
            get(new_register::register_page).post(new_register::manual_post),
        )
        .route("/nova-kasa/kasa/z-dps", post(new_register::ask_again_post))
        .route("/nova-kasa/kasa/obraty", post(new_register::pick_post))
        .route(
            "/nova-kasa/perevirka",
            get(new_register::review_page).post(new_register::add_post),
        )
        .route(
            "/kasa/:fn/kasyr",
            get(cashier::form)
                .post(cashier::post)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/kasa/:fn/kasyr/:inn/klyuch",
            post(cashier::renew_post).layer(DefaultBodyLimit::max(MAX_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/kasa/:fn/kasyr/:inn/vyluchennia",
            get(cashier::remove_confirm).post(cashier::remove_post),
        )
        .route(
            "/kasa/:fn/kasyr/:inn/osnovnyi",
            get(cashier::primary_confirm).post(cashier::primary_post),
        )
        .route(
            "/kasa/:fn/kasyr-osnovnyi/skasuvannia",
            post(cashier::primary_cancel),
        )
        .route("/kasa/:fn/nalashtuvannia", get(settings::page))
        .route(
            "/kasa/:fn/nalashtuvannia/oflain",
            post(settings::offline_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/z-za-rozkladom",
            post(settings::scheduled_z_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/zalyshok-hotivky",
            post(settings::cash_carry_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/zaokruhlennia",
            post(settings::cash_rounding_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/shapka",
            post(settings::header_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/aktsyz",
            post(settings::excise_sale_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/slukhach",
            post(settings::listener_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/merezha",
            post(network::network_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/kliuch",
            post(network::key_add_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/kliuch/:key/vidklykaty",
            post(network::key_revoke_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/kliuch-oboviazkovyi",
            post(network::key_required_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/storinky",
            post(network::origins_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/https",
            post(network::https_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/https/onovyty",
            post(network::certificate_renew_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/https/svii",
            post(network::certificate_files_post),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/dostup/sertyfikat",
            get(network::certificate_file),
        )
        .route("/kasa/:fn/nalashtuvannia/podatky", post(settings::tax_add))
        .route(
            "/kasa/:fn/nalashtuvannia/podatky/:tx",
            post(settings::tax_change),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/podatky/:tx/vydalyty",
            post(settings::tax_remove),
        )
        .route("/kasa/:fn/nalashtuvannia/oplaty", post(settings::pay_add))
        .route(
            "/kasa/:fn/nalashtuvannia/oplaty/:idx",
            post(settings::pay_change),
        )
        .route(
            "/kasa/:fn/nalashtuvannia/oplaty/:idx/vydalyty",
            post(settings::pay_remove),
        )
        .route("/kasa/:fn/nalashtuvannia/prapory", post(settings::flag_set))
        .route("/kasa/:fn/konsol", get(console::page))
        .route("/kasa/:fn/konsol/:op", post(console::post))
        .route("/kasa/:fn/obsluhovuvannia", get(maintenance::page))
        .route(
            "/kasa/:fn/obsluhovuvannia/:command",
            post(maintenance::post),
        )
        .route("/kasa/:fn", get(pages::register))
        .route("/kasa/:fn/zminy", get(ledger::shifts))
        .route("/kasa/:fn/zmina/:shift", get(ledger::shift))
        .route("/kasa/:fn/chek/:doc", get(ledger::receipt))
        .route("/kasa/:fn/chek/:doc/:file", get(ledger::receipt_file))
        .route("/diahnostyka", get(diagnostics::page))
        .route("/diahnostyka.txt", get(diagnostics::text))
        .route("/diahnostyka/:fn/dps", post(diagnostics::check_post))
        .route("/kasa/:fn/zvit", get(ledger::period))
        .route("/kasa/:fn/chek/:doc/druk", get(print::document))
        .route("/kasa/:fn/druk/x", get(print::x_report))
        .route("/kasa/:fn/druk/ostannii", get(print::last_receipt))
        .route("/kasa/:fn/druk/ostannii-z", get(print::last_z))
        .route("/kasa/:fn/zvit/druk", get(print::period))
        .route("/kasa/:fn/nalashtuvannia/druk", post(settings::print_post))
        .route("/static/druk/:file", get(print::asset))
        .route("/login", get(pages::login_form).post(pages::login_post))
        .route("/logout", axum::routing::post(pages::logout))
        .route("/pin", get(pages::pin_form).post(pages::pin_post))
        .route("/static/app.css", get(pages::css))
        .fallback(pages::not_found)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// Host check + POST origin check, then the security headers on whatever is answered. A `GET`
/// sent to the sign-in page takes the asked address along ([`pages::keep_asked`]).
async fn guard(State(state): State<AdminUiState>, req: Request, next: Next) -> Response {
    let origins = &state.inner.origins;
    let asked = (req.method() == Method::GET).then(|| req.uri().clone());
    let mut resp = if !origins.host_ok(req.headers()) {
        forbidden("Невідома адреса сторінки (Host). Відкрийте адмінку за адресою 127.0.0.1 або localhost.")
    } else if !origins.post_origin_ok(req.method(), req.headers()) {
        forbidden("Запит прийшов не зі сторінки адмінки.")
    } else {
        next.run(req).await
    };
    if let Some(asked) = asked.as_ref().and_then(|u| u.path_and_query()) {
        pages::keep_asked(&mut resp, asked.as_str());
    }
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
