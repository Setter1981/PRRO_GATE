//! Harness of the cash-console and scheduled-Z tests (slice B): a booted app (real migrated
//! databases), one register with three cashiers (the primary who opens shifts, a plain cashier,
//! a senior cashier), the register's REST listener in the config, the real registry with a
//! fixture key per cashier, a GENERATIVE stub tax service (answers every document; nothing goes
//! to the network), the ONE production write path, and the admin router with settings and the
//! console wired to that write path — the way the supervisor wires them.
#![allow(dead_code)]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use prro::admin_ui::{AdminSettings, AdminUiState};
use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use crate::admin_ui_common::{get, post, send, BOUND};
use crate::common::det_signing_ctx_for;

pub const FN: &str = "4000000055";
/// The primary cashier — opens the shifts in these tests.
pub const OPENER: &str = "1111111111";
/// An ordinary cashier of the register.
pub const PLAIN: &str = "2222222222";
/// A senior cashier of the register (cached role, as the tax service would return it).
pub const SENIOR: &str = "3333333333";
pub const DRIVER: &str = "pos-console";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("../fixtures/SELF_SIGNED_ENC_6929.cer");

/// A tax service that accepts every document: `send_chk` → a fresh fiscal number, `last_chk`
/// → the receipt for the last one.
#[derive(Default)]
pub struct GenDps {
    sent: AtomicUsize,
    last_chks: AtomicUsize,
    last_chk_down_from: std::sync::Mutex<Option<usize>>,
}

impl GenDps {
    /// `last_chk` answers `answers` more times, then cannot be reached (`None`: always answers).
    pub fn last_chk_down_after(&self, answers: Option<usize>) {
        let asked = self.last_chks.load(Ordering::SeqCst);
        *self.last_chk_down_from.lock().unwrap() = answers.map(|n| asked + n);
    }
    pub fn sent(&self) -> usize {
        self.sent.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsChannel for GenDps {
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }
    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sent.fetch_add(1, Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("70000{n:05}"),
            id_sign: vec![],
            data_sign: vec![],
        })
    }
    async fn last_chk(&self, _f: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        let asked = self.last_chks.fetch_add(1, Ordering::SeqCst);
        let down_from = *self.last_chk_down_from.lock().unwrap();
        if down_from.is_some_and(|from| asked >= from) {
            return Err(DpsError::Transport("stub: no link".into()));
        }
        let n = self.sent.load(Ordering::SeqCst).saturating_sub(1);
        Ok(CheckAck {
            id: format!("70000{n:05}"),
            id_sign: vec![],
            data_sign: vec![0xA5; 64],
        })
    }
    async fn ping(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: "PING".into(),
            id_sign: vec![],
            data_sign: vec![],
        })
    }
    async fn status_rro(&self, _f: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: false,
            online: true,
            last_signer: "stub".into(),
        })
    }
    async fn info_rro(&self, _f: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Internal("stub: info_rro not scripted".into()))
    }
    async fn ask_offline_codes(&self, _e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal("stub: no offline codes".into()))
    }
}

/// Every cashier's key: a deterministic signer whose session carries the real fixture
/// certificate (so the per-register CMS builds).
pub struct FixtureLoader;

#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

pub fn config_toml(dir: &Path) -> String {
    config_toml_with(dir, "")
}

/// [`config_toml`] with `listeners_before` — more `[[listeners]]` tables — placed before the
/// register's REST listener.
pub fn config_toml_with(dir: &Path, listeners_before: &str) -> String {
    let p = |name: &str| dir.join(name).display().to_string().replace('\\', "/");
    format!(
        r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{main}"
secure_db_path = "{secure}"

[admin_ui]
enabled = false
listen = "{BOUND}"
{listeners_before}
[[listeners]]
type = "rest_http"
port = 18555
driver_id = "{DRIVER}"
fn = "{FN}"
"#,
        main = p("main.db"),
        secure = p("secure.db"),
    )
}

pub struct Stand {
    pub dir: tempfile::TempDir,
    pub cfg: AppConfig,
    pub app: App,
    pub dps: Arc<GenDps>,
    pub registry: Arc<BindingsRegistry>,
    pub write_path: Arc<dyn WritePathEntry>,
    pub router: Router,
}

impl Stand {
    pub fn db(&self) -> &SqlitePool {
        self.app.db()
    }
}

/// The stand; `console` — whether the admin page gets the write path (the supervisor does).
pub async fn stand_with(console: bool) -> Stand {
    stand_full(console, "").await
}

/// The stand over [`config_toml_with`]`(listeners_before)`.
pub async fn stand_full(console: bool, listeners_before: &str) -> Stand {
    stand_from(console, |dir| config_toml_with(dir, listeners_before)).await
}

/// The stand over the config `config(dir)` writes for its temporary directory (the
/// databases must be `main.db` / `secure.db` in it).
pub async fn stand_from(console: bool, config: impl FnOnce(&Path) -> String) -> Stand {
    let dir = tempfile::tempdir().expect("tempdir");
    let text = config(dir.path());
    let cfg = AppConfig::from_toml(&text).expect("config");
    let app = App::boot(cfg.clone()).await.expect("boot");
    fn_cfg::insert(
        app.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("register");
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .expect("default tax groups and payment forms");
    for (id, name) in [
        (OPENER, "Олена Основна"),
        (PLAIN, "Петро Звичайний"),
        (SENIOR, "Степан Старший"),
    ] {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: id.into(),
                fiscal_number: FN.into(),
                name: name.into(),
                key_path: format!("/keys/{id}.jks"),
                key_pass_enc: Coding::encode(b"secret").expect("encode"),
            },
        )
        .await
        .expect("cashier");
    }
    sqlx::query(
        "INSERT INTO cashier_roles (fiscal_number, cashier_id, senior, dps_status, matched_by, \
         refreshed_at) VALUES (?, ?, 1, 0, 'CERT_SERIAL', '2026-12-01T00:00:00Z')",
    )
    .bind(FN)
    .bind(SENIOR)
    .execute(app.db())
    .await
    .expect("senior role");
    // The post-reconcile baseline of a fresh register: online, no shift.
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .expect("node_state");

    let dps = Arc::new(GenDps::default());
    let registry = Arc::new(
        BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            dps.clone() as Arc<dyn DpsChannel>,
            &FixtureLoader,
        )
        .await
        .expect("registry"),
    );
    let write_path = production_write_path(app.clone(), registry.clone());
    let settings = AdminSettings {
        config: cfg.clone(),
        keys_dir: dir.path().join("keys"),
        loader: Arc::new(FixtureLoader),
        provider: Arc::new(prro::crypto::InProcessProvider::new()),
    };
    let state = AdminUiState::with_clock(
        app.db().clone(),
        app.db_secure().clone(),
        None,
        BOUND.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    )
    .with_settings(settings);
    let state = if console {
        state.with_console(write_path.clone())
    } else {
        state
    };
    let router = prro::admin_ui::router(state);
    Stand {
        dir,
        cfg,
        app,
        dps,
        registry,
        write_path,
        router,
    }
}

pub async fn stand() -> Stand {
    stand_with(true).await
}

/// Sign in with the factory admin PIN: the session cookie and its CSRF token.
pub async fn sign_in(router: &Router) -> (String, String) {
    let page = send(router, get("/login", None)).await;
    let token = page.cookie_value("prro_login_csrf").expect("login csrf");
    let r = send(
        router,
        post(
            "/login",
            Some(&format!("prro_login_csrf={token}")),
            &[("csrf", &token), ("pin", "2101")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 303, "{}", r.body);
    let cookie = format!("prro_admin={}", r.cookie_value("prro_admin").unwrap());
    let csrf = send(router, get("/pin", Some(&cookie))).await.csrf();
    (cookie, csrf)
}

/// The value of hidden field `name` inside the form that posts to `action`.
pub fn form_field(body: &str, action: &str, name: &str) -> String {
    let start = body
        .find(&format!("action=\"{action}\""))
        .unwrap_or_else(|| panic!("no form {action} on the page"));
    let rest = &body[start..];
    let end = rest.find("</form>").expect("form end");
    let form = &rest[..end];
    let marker = format!("name=\"{name}\" value=\"");
    let at = form
        .find(&marker)
        .unwrap_or_else(|| panic!("no {name} in form {action}"))
        + marker.len();
    form[at..at + form[at..].find('"').unwrap()].to_string()
}

pub fn konsol(op: &str) -> String {
    format!("/kasa/{FN}/konsol/{op}")
}

pub async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

pub async fn docs_of(pool: &SqlitePool, doc_type: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_one(pool)
    .await
    .unwrap()
}

pub async fn shift_state(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}
