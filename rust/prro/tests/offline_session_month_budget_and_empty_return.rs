//! Two offline-handling defects found by reading, confirmed here through the real code paths.
//!
//! D1. The 168-hours-a-month offline counter (`time_budget::compute_budgets_for_fn`, the one
//!     the sale admission gate, the automatic offline entry and the admin pages read) must
//!     count a session the drain CLOSED as its own length — not as "still open" and growing
//!     with the clock. The session is closed the way production closes it: go offline, an
//!     offline sale, the return-online probe, the drain finishes the session.
//!
//! D2. An offline session in which NOTHING was issued (the operator went offline and nobody
//!     sold) must return the register ONLINE on the automatic loops alone (the probe tick,
//!     then the drain and convergence ticks), with no operator command.
//!
//! The tax service is a stub that behaves like the real one where it matters here (the same
//! one as `offline_session_begin_and_restart_drain.rs`): it opens an offline session on a
//! BEGIN, closes it on an END, and rejects an offline document sent outside one. Nothing here
//! contacts the real tax service.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::config::AppConfig;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{OfflineSessionId, RequestId, ShiftId};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::types::{DbOfflineSessionId, DbShiftId};
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome};
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::{self, FixedClock};
use prro::services::write_path::inline;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::App;
use prro_crypto::cms::signed_data::extract_econtent;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

const FN: &str = "4000000001";
const TN: &str = "12345678";
const CASHIER: &str = "test-cashier";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;

// ─── A real ATTACHED CMS around the signed content (no key: the signature value is stubbed) ───

/// Committed self-signed X.509 test cert (DER) — public, no key material.
const TEST_CERT_DER: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/SELF_SIGNED_ENC_6929.cer"
));

struct StubRawSigner;
impl RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// A signer whose output is an attached CMS, so the stub tax service can read what it is sent
/// (`<C T="109">` = BEGIN, `<C T="110">` = END).
struct AttachedCmsCrypto;

#[async_trait]
impl CryptoProvider for AttachedCmsCrypto {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        let signer = StubRawSigner;
        let cms = CmsSigner {
            cert_der: TEST_CERT_DER,
            signer: &signer,
            profile: CmsProfile::Dstu4145WithGost34311Pb,
        }
        .sign_with(
            request.canonical_xml,
            CmsBuildOptions {
                attached: true,
                signing_time: Some(std::time::SystemTime::now()),
            },
        )
        .expect("attached CMS over the committed test cert")
        .cms_der;
        Ok(SignedCmsBytes(cms))
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unreachable!("verify_dstu is not exercised here");
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unreachable!("unwrap_envelope is not exercised here");
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: std::time::Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("fetch_cert_by_ski is not exercised here");
    }
}

fn signing_ctx() -> SigningContext {
    SigningContext {
        provider: Arc::new(AttachedCmsCrypto) as Arc<dyn CryptoProvider>,
        session: SigningSession::new_for_test("operator-1".into(), [0u8; 32], vec![]),
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
}

fn fn_sign() -> CheckSignBlob {
    CheckSignBlob(vec![0xAB, 0xCD])
}

// ─── The tax service, stubbed ───

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Begin,
    End,
    Other,
}

/// One `send_chk` the tax service received.
#[derive(Debug, Clone)]
struct Received {
    kind: Kind,
    offline: bool,
    /// `None` = accepted; `Some(code)` = rejected with that code.
    rejected: Option<i32>,
}

/// Remembers, like the real tax service, whether the register has an offline session open
/// (opened by a BEGIN, closed by an END) and rejects an offline document sent outside one.
struct TaxService {
    offline_session_open: Mutex<bool>,
    received: Mutex<Vec<Received>>,
    last_accepted_id: Mutex<Option<String>>,
    accepted: AtomicUsize,
}

impl TaxService {
    fn new() -> Self {
        Self {
            offline_session_open: Mutex::new(false),
            received: Mutex::new(Vec::new()),
            last_accepted_id: Mutex::new(None),
            accepted: AtomicUsize::new(0),
        }
    }
    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
    fn rejections(&self) -> Vec<Received> {
        self.received()
            .into_iter()
            .filter(|r| r.rejected.is_some())
            .collect()
    }
}

fn kind_of(envelope: &CheckEnvelope) -> Kind {
    let content = extract_econtent(&envelope.check_sign).unwrap_or_default();
    let xml = String::from_utf8_lossy(&content);
    if xml.contains(r#"<C T="109">"#) || xml.contains("<C T='109'>") {
        Kind::Begin
    } else if xml.contains(r#"<C T="110">"#) || xml.contains("<C T='110'>") {
        Kind::End
    } else {
        Kind::Other
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let kind = kind_of(&envelope);
        let offline = !envelope.id_offline.is_empty();
        let rejected = {
            let mut open = self.offline_session_open.lock().unwrap();
            match kind {
                Kind::Begin => {
                    *open = true;
                    None
                }
                Kind::End => {
                    *open = false;
                    None
                }
                Kind::Other if offline && !*open => Some(-5),
                Kind::Other => None,
            }
        };
        self.received.lock().unwrap().push(Received {
            kind,
            offline,
            rejected,
        });
        if let Some(code) = rejected {
            return Err(DpsError::Server {
                code,
                message: "offline id in online mode".into(),
            });
        }
        let n = self.accepted.fetch_add(1, Ordering::SeqCst);
        let id = format!("SFN-{n}");
        *self.last_accepted_id.lock().unwrap() = Some(id.clone());
        Ok(CheckAck {
            id,
            id_sign: vec![],
            data_sign: vec![],
        })
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        match self.last_accepted_id.lock().unwrap().clone() {
            Some(id) => Ok(CheckAck {
                id,
                id_sign: vec![],
                data_sign: vec![0xDE; 64],
            }),
            None => Err(DpsError::Transport("nothing accepted yet".into())),
        }
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("ping is not exercised here")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
        })
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        unreachable!("info_rro is not exercised here")
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        unreachable!("codes are seeded here, not requested")
    }
}

// ─── The register ───

async fn boot_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("month.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let app = App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ))
        .unwrap(),
    )
    .await
    .unwrap();
    (dir, app)
}

/// A register trading online (config, an open shift, `node_state` ONLINE) with 20 offline codes.
async fn seed_online_register(pool: &SqlitePool) {
    fn_repo::insert(
        pool,
        &NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: TN.into(),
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
    .unwrap();
    let shift_id = ShiftId::new();
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
            cash_balance_kop, opened_by_cashier_id) VALUES (?, ?, 1, 'OPENED', 'ONLINE', 0, ?)",
    )
    .bind(DbShiftId(shift_id))
    .bind(FN)
    .bind(CASHIER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) VALUES (?, ?, ?, ?, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Opened.as_str())
    .bind(DbShiftId(shift_id))
    .execute(pool)
    .await
    .unwrap();
    let codes: Vec<String> = (0..20).map(|i| format!("code-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed offline codes");
}

/// One operation through the real write path against `tax`.
async fn fiscalize(
    app: &App,
    tax: &TaxService,
    op: &str,
    payload: &str,
    idem: &str,
    total: Option<i64>,
) -> Result<FiscalOutcome, FiscalError> {
    let entry = NewInboxEntry {
        request_id: *RequestId::new().as_bytes(),
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key: idem.into(),
        payload_json: payload.into(),
        payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some(Utc::now().to_rfc3339()),
        total_sum_kop: total,
    };
    let row = match inbox::insert(app.db(), &entry).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh inbox row, got {other:?}"),
    };
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
    inline::run(
        app.db(),
        app.db_secure(),
        tax,
        &signing_ctx(),
        &fn_sign(),
        &guard,
        &row,
        time_budget::system_gate(),
    )
    .await
}

async fn sell(app: &App, tax: &TaxService, idem: &str) -> DocState {
    fiscalize(app, tax, "SELL", SELL_PAYLOAD, idem, Some(TOTAL_KOP))
        .await
        .unwrap_or_else(|e| panic!("sale {idem} must complete: {e:?}"))
        .document_state
}

async fn go_offline(app: &App) {
    prro::admin::go_offline(app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
}

/// The link is back, and the supervisor's AUTOMATIC loops tick: the return-online probe
/// (`OFFLINE → GOING_ONLINE`), then up to three rounds of the scheduled drain tick and the
/// online-convergence tick. Every tick must succeed. No operator command is used.
async fn automatic_return_ticks(app: &App, tax: &TaxService) {
    let probe = return_online_probe::run_tick_for_fn(app.db(), tax, FN, &fn_sign())
        .await
        .expect("probe tick");
    assert!(
        matches!(probe, return_online_probe::TickOutcome::Success { .. }),
        "the probe sees the tax service online and flips the register: {probe:?}"
    );
    assert_eq!(
        node_mode(app.db()).await,
        "GOING_ONLINE",
        "probe → GOING_ONLINE"
    );
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let view = RuntimeView {
        dps: tax,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    for tick in 0..3 {
        let drained = app.drain_offline_backlog_scheduled(FN, &view).await;
        assert!(
            drained.is_ok(),
            "drain tick {tick} must succeed: {drained:?}"
        );
        let converged = app.converge_online_for_fn(FN, &view).await;
        assert!(
            converged.is_ok(),
            "convergence tick {tick} must succeed: {converged:?}"
        );
        if node_mode(app.db()).await == "ONLINE" {
            return;
        }
    }
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn audit_count(pool: &SqlitePool, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// What an empty-session close must not move: the shift (state + id), the next local number,
/// the chain seed, the documents, the unused offline codes.
type LedgerSnapshot = (String, Option<Vec<u8>>, i64, Option<Vec<u8>>, i64, i64);

async fn ledger_snapshot(pool: &SqlitePool) -> LedgerSnapshot {
    let (shift_state, shift_id, next_lnd, seed): (String, Option<Vec<u8>>, i64, Option<Vec<u8>>) =
        sqlx::query_as(
            "SELECT shift_state, current_shift_id, next_lnd, last_known_unsigned_xml_sha256 \
             FROM node_state WHERE fiscal_number = ?",
        )
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap();
    let docs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(pool)
            .await
            .unwrap();
    let unused_codes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    (shift_state, shift_id, next_lnd, seed, docs, unused_codes)
}

/// `(state, opened_at, closed_at)` of the register's only offline session.
async fn only_session(pool: &SqlitePool) -> (String, String, Option<String>) {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT state, opened_at, closed_at FROM offline_sessions WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "exactly one offline session: {rows:?}");
    rows.into_iter().next().unwrap()
}

/// The test's OWN reading of a stored instant, independent of the code under test: RFC 3339,
/// or SQLite's `CURRENT_TIMESTAMP` form (`YYYY-MM-DD HH:MM:SS`, UTC).
fn instant(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").map(|n| n.and_utc())
        })
        .unwrap_or_else(|e| panic!("stored instant {s:?} is neither RFC 3339 nor SQLite: {e}"))
}

/// Seconds of `[start, end)` that fall in the calendar month (UTC) containing `now` — what a
/// CLOSED session contributes to that month, whatever `now` is.
fn closed_session_month_seconds(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
) -> i64 {
    // The month is the calendar month in Kyiv, as the gateway counts the limit (bd `PRRO_GATE-6g5m`:
    // a month taken by UTC is another month on the last evening of every month).
    let kyiv = chrono_tz::Europe::Kiev;
    let now = now.with_timezone(&kyiv);
    let first_of = |year: i32, month: u32| {
        kyiv.with_ymd_and_hms(year, month, 1, 0, 0, 0)
            .unwrap()
            .with_timezone(&Utc)
    };
    let month_start = first_of(now.year(), now.month());
    let (ny, nm) = if now.month() == 12 {
        (now.year() + 1, 1)
    } else {
        (now.year(), now.month() + 1)
    };
    let next_month = first_of(ny, nm);
    (end.min(next_month) - start.max(month_start))
        .num_seconds()
        .max(0)
}

// ─── D1 ───

/// A session the drain closed the production way counts its own length toward the month's
/// 168 hours — hours, days and a week later — and its `closed_at` is stored in the same form
/// as its `opened_at` (RFC 3339).
#[tokio::test]
async fn a_session_the_drain_closed_counts_its_own_length_in_the_month_not_the_time_since() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    assert_eq!(sell(&app, &tax, "online-1").await, DocState::Ack);
    let sent_before = tax.received().len();

    go_offline(&app).await;
    assert_eq!(
        sell(&app, &tax, "offline-1").await,
        DocState::OfflineLocalAck,
        "the offline sale is issued locally"
    );
    automatic_return_ticks(&app, &tax).await;
    assert_eq!(node_mode(app.db()).await, "ONLINE", "the drain finished");
    assert!(tax.rejections().is_empty(), "{:?}", tax.rejections());
    let wire: Vec<Kind> = tax.received()[sent_before..]
        .iter()
        .map(|r| r.kind)
        .collect();
    assert_eq!(
        (wire.first(), wire.last()),
        (Some(&Kind::Begin), Some(&Kind::End)),
        "the drain sent the session BEGIN first and END last: {wire:?}"
    );

    let (state, opened_at, closed_at) = only_session(app.db()).await;
    assert_eq!(state, "CLOSED", "the drain closed the session");
    let closed_at = closed_at.expect("a CLOSED session carries closed_at");
    let (opened, closed) = (instant(&opened_at), instant(&closed_at));

    let real_now = Utc::now();
    for hours_later in [1_i64, 6, 72, 7 * 24] {
        let now = real_now + Duration::hours(hours_later);
        let budgets = time_budget::compute_budgets_for_fn(app.db(), &FixedClock::new(now), FN)
            .await
            .unwrap();
        assert_eq!(
            budgets.session_seconds, None,
            "no session is open {hours_later}h later"
        );
        assert_eq!(
            budgets.month_seconds,
            Some(closed_session_month_seconds(opened, closed, now)),
            "{hours_later}h after the drain closed it (opened_at {opened_at:?}, closed_at \
             {closed_at:?}), the session must count its own length toward the month, not keep \
             running with the clock"
        );
    }

    assert!(
        DateTime::parse_from_rfc3339(&closed_at).is_ok(),
        "closed_at is stored in the form opened_at is (RFC 3339): closed_at {closed_at:?}, \
         opened_at {opened_at:?}"
    );
    assert!(
        closed >= opened,
        "the session cannot close before it opened: closed_at {closed_at:?}, opened_at \
         {opened_at:?}"
    );
}

/// An installation that closed sessions BEFORE the fix holds `closed_at` in SQLite's
/// `CURRENT_TIMESTAMP` form (`YYYY-MM-DD HH:MM:SS`, UTC). Such a row must be read as the UTC
/// instant it is: a ten-minute outage on 1 December counts ten minutes in December.
#[tokio::test]
async fn a_session_closed_before_the_fix_in_the_sqlite_form_counts_its_own_length() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, \
            closed_at) VALUES (?, ?, 'CLOSED', '2026-12-01T10:00:00.123456789+00:00', \
            '2026-12-01 10:10:00')",
    )
    .bind(DbOfflineSessionId(OfflineSessionId::new()))
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();

    // The last instant is the last second of December in Kyiv (re-based 2026-12-20: the month
    // is the Kyiv calendar month; 23:59:59 UTC on 31 December is already January there).
    for now in [
        "2026-12-01T10:30:00Z",
        "2026-12-08T00:00:00Z",
        "2026-12-31T21:59:59Z",
    ] {
        let budgets =
            time_budget::compute_budgets_for_fn(app.db(), &FixedClock::from_rfc3339(now), FN)
                .await
                .unwrap();
        assert_eq!(
            budgets.month_seconds,
            Some(599),
            "at {now}: the legacy row is ten minutes (less the opening fraction), not 'still open'"
        );
    }
    let next_month = time_budget::compute_budgets_for_fn(
        app.db(),
        &FixedClock::from_rfc3339("2027-01-05T00:00:00Z"),
        FN,
    )
    .await
    .unwrap();
    assert_eq!(
        next_month.month_seconds,
        Some(0),
        "a December session counts nothing in January"
    );
}

/// D1's sibling, found while tracing D1: an ABORTED session carries no `closed_at` (operator
/// pin: ABORTED stamps `reason_abort` only), and the month recompute clamps a missing end to
/// `now` — so a session aborted today keeps counting toward this month AND every later month
/// (`[first of the month, now)`), for ever. Production aborts a session in
/// `shift_release::release_after_ruling`; this drives the W5 service's abort, which writes the
/// same row. Was RED on main; ruling 2026-12-12: an ABORTED session carries its own end mark,
/// `aborted_at` (migration 047), and `closed_at` stays NULL (the frozen
/// `offline_session_state_machine.rs` pin holds).
#[tokio::test]
async fn an_aborted_session_does_not_count_toward_later_months() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let sessions =
        prro::services::offline_session::OfflineSessionService::new(Arc::new(app.db().clone()));
    let id = sessions.open_session(FN).await.expect("open a session");
    sessions
        .abort_session(
            id,
            prro::db::models::enums::OfflineSessionState::Open,
            "aborted at once",
        )
        .await
        .expect("abort it");

    let row: (String, String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT state, opened_at, closed_at, aborted_at FROM offline_sessions \
         WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    let (state, opened_at, closed_at, aborted_at) = row;
    assert_eq!(state, "ABORTED");
    assert_eq!(
        closed_at, None,
        "ABORTED never stamps closed_at (operator pin)"
    );
    let aborted_at = aborted_at.expect("ABORTED stamps aborted_at");
    let aborted = DateTime::parse_from_rfc3339(&aborted_at)
        .unwrap_or_else(|e| panic!("aborted_at {aborted_at:?} is RFC 3339: {e}"))
        .with_timezone(&Utc);
    let opened = instant(&opened_at);
    let an_hour_later = Utc::now() + Duration::hours(1);
    assert_eq!(
        time_budget::compute_budgets_for_fn(app.db(), &FixedClock::new(an_hour_later), FN)
            .await
            .unwrap()
            .month_seconds,
        Some(closed_session_month_seconds(opened, aborted, an_hour_later)),
        "an hour later the aborted session counts its own length, not the hour since"
    );

    let in_forty_days = Utc::now() + Duration::days(40);
    let budgets =
        time_budget::compute_budgets_for_fn(app.db(), &FixedClock::new(in_forty_days), FN)
            .await
            .unwrap();
    assert_eq!(
        budgets.month_seconds,
        Some(0),
        "a session aborted 40 days ago counts nothing in this month"
    );
}

// ─── D2 ───

/// The operator went offline and nothing was issued. When the tax service is reachable
/// again, the automatic loops alone (probe, drain, convergence) bring the register ONLINE,
/// the empty session is finished, nothing is sent for it, and a sale is accepted online.
///
/// Was RED on main (2026-12-12): after the probe and three drain + convergence ticks the node
/// was still `GOING_ONLINE` and the session still `OPEN` — the drain's empty-backlog branch
/// only wrote `OFFLINE_DRAIN_SKIPPED_EMPTY_BACKLOG`, and nothing (automatic or operator) moved
/// a register out of that.
#[tokio::test]
async fn an_offline_session_with_no_documents_returns_online_on_the_automatic_ticks_alone() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    assert_eq!(sell(&app, &tax, "online-1").await, DocState::Ack);
    let sent_before = tax.received().len();
    let before = ledger_snapshot(app.db()).await;

    go_offline(&app).await;
    // Nothing is issued while offline.
    automatic_return_ticks(&app, &tax).await;

    assert_eq!(
        node_mode(app.db()).await,
        "ONLINE",
        "an empty offline session must not hold the register in GOING_ONLINE"
    );
    let (state, _opened_at, closed_at) = only_session(app.db()).await;
    assert_eq!(state, "CLOSED", "the empty session is closed");
    let closed_at = closed_at.expect("a CLOSED session carries closed_at");
    assert!(
        DateTime::parse_from_rfc3339(&closed_at).is_ok(),
        "closed_at is RFC 3339: {closed_at:?}"
    );
    assert_eq!(
        (
            audit_count(app.db(), "OFFLINE_DRAIN_EMPTY_SESSION_CLOSED").await,
            audit_count(app.db(), "OFFLINE_DRAIN_RECOVERED_FINALIZE").await,
            audit_count(app.db(), "OFFLINE_DRAIN_COMPLETED").await,
        ),
        (1, 0, 0),
        "closed by the EMPTY-session variant, and by it only"
    );
    assert_eq!(
        (
            audit_count(app.db(), "OFFLINE_SESSION_DRAIN_STARTED").await,
            audit_count(app.db(), "OFFLINE_SESSION_CLOSED").await,
        ),
        (1, 1),
        "the session's own OPEN → DRAINING → CLOSED rows are written"
    );
    let payload: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log \
         WHERE event_type = 'OFFLINE_DRAIN_EMPTY_SESSION_CLOSED'",
    )
    .fetch_one(app.db())
    .await
    .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["entry_reason"], "empty_session", "{payload}");
    assert_eq!(payload["finalized"], true, "{payload}");
    assert_eq!(
        ledger_snapshot(app.db()).await,
        before,
        "no document, no local number, no offline code, no chain-seed move, shift untouched"
    );
    assert_eq!(
        tax.received().len(),
        sent_before,
        "nothing is sent for a session in which nothing was issued: {:?}",
        &tax.received()[sent_before..]
    );
    assert!(
        !tax.received().iter().any(|r| r.offline),
        "no offline document reached the tax service"
    );
    assert_eq!(
        sell(&app, &tax, "online-after").await,
        DocState::Ack,
        "the register sells online again"
    );
    prro::db::invariant_scan::assert_clean(app.db()).await;
}

/// The operator went offline before the morning shift (no shift open: `CLOSED`, no current
/// shift) and nothing was issued. The automatic ticks bring the register ONLINE without
/// touching the shift, and the morning shift then opens online.
#[tokio::test]
async fn an_empty_session_with_no_open_shift_returns_online_and_the_shift_opens_online() {
    let (_dir, app) = boot_app().await;
    seed_register_without_shift(app.db(), NodeMode::Online).await;
    let tax = TaxService::new();
    let before = ledger_snapshot(app.db()).await;

    go_offline(&app).await;
    automatic_return_ticks(&app, &tax).await;

    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(only_session(app.db()).await.0, "CLOSED");
    assert_eq!(
        ledger_snapshot(app.db()).await,
        before,
        "the shift stays CLOSED with no current shift; nothing else moved"
    );
    assert!(tax.received().is_empty(), "{:?}", tax.received());
    assert_eq!(
        audit_count(app.db(), "OFFLINE_DRAIN_EMPTY_SESSION_CLOSED").await,
        1
    );

    let open = fiscalize(
        &app,
        &tax,
        "SHIFT_OPEN",
        r#"{"opening_sum_kop":0}"#,
        "open-morning",
        None,
    )
    .await
    .expect("online SHIFT_OPEN");
    assert_eq!(open.document_state, DocState::Ack, "the shift opens online");
    assert_eq!(sell(&app, &tax, "first-sale").await, DocState::Ack);
}

// ─── D2, seeded: the drain over an empty session, state by state ───

/// A register config with 20 offline codes, `node_state` in `mode` with NO shift (`CLOSED`,
/// no current shift — the state of a register before its first shift).
async fn seed_register_without_shift(pool: &SqlitePool, mode: NodeMode) {
    seed_register_node(pool, mode, ShiftState::Closed).await;
}

async fn seed_register_node(pool: &SqlitePool, mode: NodeMode, shift_state: ShiftState) {
    fn_repo::insert(
        pool,
        &NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: TN.into(),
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
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd, \
          backend_profile_id, transport_profile_id) VALUES (?, ?, ?, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(mode.as_str())
    .bind(shift_state.as_str())
    .execute(pool)
    .await
    .unwrap();
    let codes: Vec<String> = (0..20).map(|i| format!("code-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed offline codes");
}

async fn seed_session(pool: &SqlitePool, state: &str) -> OfflineSessionId {
    let id = OfflineSessionId::new();
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, ?, '2026-12-01T08:00:00+00:00')",
    )
    .bind(DbOfflineSessionId(id))
    .bind(FN)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn session_state(pool: &SqlitePool, id: OfflineSessionId) -> String {
    sqlx::query_scalar("SELECT state FROM offline_sessions WHERE offline_session_id = ?")
        .bind(DbOfflineSessionId(id))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// One supervisor drain tick (the scheduled entry), against a tax service that records.
async fn one_drain_tick(app: &App, tax: &TaxService) {
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let view = RuntimeView {
        dps: tax,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    app.drain_offline_backlog_scheduled(FN, &view)
        .await
        .expect("drain tick");
}

/// `(node mode, session state, EMPTY_SESSION_CLOSED, RECOVERED_FINALIZE, COMPLETED, wire calls)`
/// after one drain tick over a GOING_ONLINE register whose `session_state` session has NO
/// documents, with the node's shift in `shift`.
async fn drain_over_empty_session(
    shift: ShiftState,
    session: &str,
) -> (String, String, i64, i64, i64, usize) {
    let (_dir, app) = boot_app().await;
    seed_register_node(app.db(), NodeMode::GoingOnline, shift).await;
    let id = seed_session(app.db(), session).await;
    let tax = TaxService::new();
    one_drain_tick(&app, &tax).await;
    (
        node_mode(app.db()).await,
        session_state(app.db(), id).await,
        audit_count(app.db(), "OFFLINE_DRAIN_EMPTY_SESSION_CLOSED").await,
        audit_count(app.db(), "OFFLINE_DRAIN_RECOVERED_FINALIZE").await,
        audit_count(app.db(), "OFFLINE_DRAIN_COMPLETED").await,
        tax.received().len(),
    )
}

/// Supersedes `backlog_drain_finalize::w12_crash_recovery_skips_when_session_open_with_zero_docs`,
/// which pinned the defect itself (zero documents ⇒ skip, for ever). What it really protected
/// stays: the crash-recovery finalize does not fire. The OPEN zero-document session is closed
/// by the EMPTY-session variant only, with its own audit row, and nothing is sent.
#[tokio::test]
async fn an_open_session_with_no_documents_is_closed_by_the_empty_variant_only_and_sends_nothing() {
    assert_eq!(
        drain_over_empty_session(ShiftState::Opened, "OPEN").await,
        ("ONLINE".into(), "CLOSED".into(), 1, 0, 0, 0)
    );
}

/// Supersedes `backlog_drain_finalize::w12_crash_recovery_skips_when_session_draining_with_zero_docs`
/// (a session left DRAINING with no documents — e.g. a crash mid-way through an older two-step
/// close): closed by the EMPTY-session variant only — never by the crash-recovery finalize —
/// and nothing is sent.
#[tokio::test]
async fn a_draining_session_with_no_documents_is_closed_by_the_empty_variant_only_and_sends_nothing(
) {
    assert_eq!(
        drain_over_empty_session(ShiftState::Opened, "DRAINING").await,
        ("ONLINE".into(), "CLOSED".into(), 1, 0, 0, 0)
    );
}

/// Every shift state, decided: an empty session is closed (register ONLINE, shift untouched)
/// under the states where nothing of the shift is the drain's to confirm, and is left on
/// today's skip under the pending-drain states (they imply offline documents), manual
/// reconciliation (the operator's) and ERROR (ruling).
#[tokio::test]
async fn an_empty_session_closes_under_every_shift_state_that_allows_it_and_only_those() {
    let closed = ("ONLINE".to_string(), "CLOSED".to_string(), 1, 0, 0, 0);
    let kept = ("GOING_ONLINE".to_string(), "OPEN".to_string(), 0, 0, 0, 0);
    for (shift, expected) in [
        (ShiftState::Created, &closed),
        (ShiftState::Opening, &closed),
        (ShiftState::Opened, &closed),
        (ShiftState::Closing, &closed),
        (ShiftState::Closed, &closed),
        (ShiftState::OpenedLocalPendingDrain, &kept),
        (ShiftState::ClosingLocalPendingDrain, &kept),
        (ShiftState::RequiresManualReconciliation, &kept),
        (ShiftState::Error, &kept),
    ] {
        assert_eq!(
            &drain_over_empty_session(shift, "OPEN").await,
            expected,
            "shift {}",
            shift.as_str()
        );
    }
}

/// What the superseded pins really protected, kept as its own pin: the crash-recovery
/// finalize never closes a session THAT HAS documents on a vacuous "all ACK" (a DRAINING
/// session whose only document is not an offline-mode one — zero offline documents, all of
/// them "ACK"), and the EMPTY-session variant never takes a session that has a document.
#[tokio::test]
async fn crash_recovery_never_finalizes_a_session_with_documents_on_a_vacuous_all_ack() {
    let (_dir, app) = boot_app().await;
    seed_register_node(app.db(), NodeMode::GoingOnline, ShiftState::Opened).await;
    let shift_id = ShiftId::new();
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
            cash_balance_kop, opened_by_cashier_id) VALUES (?, ?, 1, 'OPENED', 'ONLINE', 0, ?)",
    )
    .bind(DbShiftId(shift_id))
    .bind(FN)
    .bind(CASHIER)
    .execute(app.db())
    .await
    .unwrap();
    let session = seed_session(app.db(), "DRAINING").await;
    sqlx::query(
        "INSERT INTO fiscal_documents( \
            document_id, request_id, fiscal_number, shift_id, lnd, doc_type, state, \
            backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, signed_by_cashier_id, \
            offline_session_id, server_fiscal_no \
         ) VALUES (?, ?, ?, ?, 1, 'SELL', 'ACK', 'b', 't', 'ONLINE', \
            '2026-12-01T08:00:00+00:00', '{}', ?, ?, ?, 'SFN-1')",
    )
    .bind(prro::db::types::DbDocumentId(
        prro::db::models::ids::DocumentId::new(),
    ))
    .bind(RequestId::new().as_bytes().to_vec())
    .bind(FN)
    .bind(DbShiftId(shift_id))
    .bind(vec![0u8; 32])
    .bind(CASHIER)
    .bind(DbOfflineSessionId(session))
    .execute(app.db())
    .await
    .unwrap();
    let tax = TaxService::new();
    one_drain_tick(&app, &tax).await;

    assert_eq!(
        (
            node_mode(app.db()).await,
            session_state(app.db(), session).await,
            audit_count(app.db(), "OFFLINE_DRAIN_RECOVERED_FINALIZE").await,
            audit_count(app.db(), "OFFLINE_DRAIN_EMPTY_SESSION_CLOSED").await,
            audit_count(app.db(), "OFFLINE_DRAIN_SKIPPED_EMPTY_BACKLOG").await,
            tax.received().len(),
        ),
        ("GOING_ONLINE".into(), "DRAINING".into(), 0, 0, 1, 0),
        "a session with a document is neither crash-recovered on a vacuous all-ACK nor \
         closed as empty"
    );
}
