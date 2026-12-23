//! The offline sessions of a telemetry report (`telemetry::offline_sessions`) and the report a
//! change of a register's node mode brings (`telemetry::runner`).
//!
//! A register is DRIVEN through an outage — the REAL write path over a stub connection probe that
//! refuses, the real return probe over a stub `statusRro`, the real scheduled drain over a stub
//! tax service — and the report is built from the rows that leaves. The rows carry the moments
//! SQLite's clock gave them, all within a second or two here; [`spread`] sets each audit row a
//! minute apart, in the order they were written, so that every moment is told from its
//! neighbours and is compared with the one row that proves it.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, Protocol};
use prro::db::models::ids::RequestId;
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::problems::store;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::offline_sync::return_online_probe::{self, TickOutcome};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::telemetry::runner::Runner;
use prro::telemetry::{build, consent, queue, TelemetryHandle};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::RawSendObservation;
use prro::ScheduledDrainOutcome;
use prro_telemetry_contract as c;

use common::{ack, det_signing_ctx, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000023";
const CASHIER: &str = "test-cashier";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
/// [`spread`]: the audit row with id `n` is written `n` minutes after this.
const BASE: &str = "2026-12-22 00:00:00";

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

// ── the register ─────────────────────────────────────────────────────────────────────────────

struct FixtureLoader;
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

/// The connection probe before a request: answers as told.
struct Link(AtomicBool);
#[async_trait]
impl DpsReachability for Link {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// A tax service that answers only `statusRro`, once.
struct Status(Mutex<Option<Result<StatusSnapshot, DpsError>>>);
#[async_trait]
impl DpsChannel for Status {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("the return probe sends nothing")
    }
    async fn send_chk_observed(
        &self,
        _: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        unreachable!("the return probe sends nothing")
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        unreachable!("the return probe asks statusRro only")
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("the return probe asks statusRro only")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.0.lock().unwrap().take().expect("asked once")
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        unreachable!("the return probe asks statusRro only")
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        unreachable!("the return probe asks statusRro only")
    }
}

fn kvt1(sfn: &str) -> CheckAck {
    CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    app: App,
    wp: InlineWritePath,
    link: Arc<Link>,
    handle: TelemetryHandle,
}

/// A register with a shift opened ONLINE, offline codes in hand, the link up.
async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db").display().to_string();
    let cfg = AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{path}\"\n\
         secure_db_path = \"{path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8445\"\n\n[telemetry]\nurl = \"http://127.0.0.1:9\"\n"
    ))
    .unwrap();
    let handle = TelemetryHandle::new(
        &cfg,
        Arc::new(tokio::sync::Notify::new()),
        t("2026-12-22T00:00:00Z"),
    );
    let app = App::boot(cfg).await.unwrap();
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
    .unwrap();
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.into(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: "/tmp/k1.dat".into(),
            key_pass_enc: Coding::encode(b"secret1").unwrap(),
        },
    )
    .await
    .unwrap();
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))])
            .with_last_chk_queue(vec![Ok(kvt1("DPS-SFN-OPEN"))]),
    );
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let link = Arc::new(Link(AtomicBool::new(true)));
    let wp = InlineWritePath::new_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339("2026-07-07T12:30:00Z")),
    )
    .with_reachability(link.clone());
    let codes: Vec<String> = (0..6).map(|i| format!("TOS-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .unwrap();
    let rig = Rig {
        _dir: dir,
        app,
        wp,
        link,
        handle,
    };
    let state = rig
        .request("SHIFT_OPEN", r#"{"opening_sum_kop":0}"#, None)
        .await;
    assert_eq!(state, DocState::Ack, "the shift is opened online");
    rig
}

impl Rig {
    fn db(&self) -> &SqlitePool {
        self.app.db()
    }

    async fn request(&self, op: &str, payload: &str, total: Option<i64>) -> DocState {
        let request_id: [u8; 16] = *RequestId::new().as_bytes();
        let entry = NewInboxEntry {
            request_id,
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: op.into(),
            idempotency_key: format!("idem-{op}-{}", uuid::Uuid::from_bytes(request_id)),
            payload_json: payload.into(),
            payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some("2026-07-07T12:00:00Z".into()),
            total_sum_kop: total,
        };
        let InboxInsertOutcome::Created(row) = inbox::insert(self.db(), &entry).await.unwrap()
        else {
            panic!("a fresh inbox row");
        };
        self.wp.fiscalize(&row).await.unwrap().document_state
    }

    /// The link is refused: a sale and a return are issued offline.
    async fn sell_and_return_in_an_outage(&self) {
        self.link.0.store(false, Ordering::SeqCst);
        for op in ["SELL", "RETURN"] {
            let state = self.request(op, SELL_PAYLOAD, Some(15_000)).await;
            assert_eq!(state, DocState::OfflineLocalAck, "{op}");
        }
        assert_eq!(self.mode().await, "OFFLINE");
    }

    async fn probe(&self, answer: Result<StatusSnapshot, DpsError>) -> TickOutcome {
        return_online_probe::run_tick_for_fn(
            self.db(),
            &Status(Mutex::new(Some(answer))),
            FN,
            &CheckSignBlob(vec![0xAB, 0xCD]),
        )
        .await
        .unwrap()
    }

    async fn drain(&self, dps: StubDpsChannel) -> ScheduledDrainOutcome {
        let signing_ctx = det_signing_ctx();
        let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
        let view = RuntimeView {
            dps: &dps,
            signing_ctx: &signing_ctx,
            fn_sign: &fn_sign,
        };
        self.app
            .drain_offline_backlog_scheduled(FN, &view)
            .await
            .expect("the drain runs for a GOING_ONLINE register")
    }

    async fn mode(&self) -> String {
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(self.db())
            .await
            .unwrap()
    }

    async fn sql(&self, sql: &str) {
        sqlx::query(sql).execute(self.db()).await.unwrap();
    }

    async fn text(&self, sql: &str) -> String {
        sqlx::query_scalar(sql).fetch_one(self.db()).await.unwrap()
    }

    /// Set the moments apart (the file's header): each audit row a minute after the one before
    /// it; the session's own marks to its rows'; a send to its document's number of seconds after
    /// the link was found (the online shift open's — to the base, before everything).
    async fn spread(&self) {
        self.sql(&format!(
            "UPDATE audit_log SET created_at = datetime('{BASE}', '+' || audit_id || ' minutes')"
        ))
        .await;
        self.sql(
            "UPDATE offline_sessions SET \
               opened_at = (SELECT replace(created_at, ' ', 'T') || '.250Z' FROM audit_log \
                 WHERE event_type = 'OFFLINE_SESSION_OPENED' \
                   AND entity_id = lower(hex(offline_session_id))), \
               closed_at = (SELECT replace(created_at, ' ', 'T') || '.250Z' FROM audit_log \
                 WHERE event_type = 'OFFLINE_SESSION_CLOSED' \
                   AND entity_id = lower(hex(offline_session_id)))",
        )
        .await;
        self.sql(&format!(
            "UPDATE transport_trace SET started_at = COALESCE( \
               (SELECT CASE WHEN fd.doc_type = 'SHIFT_OPEN' THEN '{BASE}' \
                  ELSE datetime((SELECT MIN(created_at) FROM audit_log \
                         WHERE event_type IN ('RETURN_ONLINE_PROBE_SUCCESS','ADMIN_GO_ONLINE')), \
                       '+' || fd.lnd || ' seconds') END \
                FROM fiscal_documents fd WHERE fd.document_id = transport_trace.document_id), \
               started_at)"
        ))
        .await;
    }

    /// The moment of the first (`MIN`) or last (`MAX`) audit row of `event`, as a report says it.
    async fn row_at(&self, which: &str, event: &str) -> Option<String> {
        Some(
            self.text(&format!(
                "SELECT replace(created_at, ' ', 'T') || 'Z' FROM audit_log WHERE audit_id = \
                 (SELECT {which}(audit_id) FROM audit_log WHERE event_type = '{event}')"
            ))
            .await,
        )
    }

    async fn report(&self, now: &str) -> (c::Report, String) {
        let b = build::build(
            self.db(),
            build::Inputs {
                handle: &self.handle,
                level: 1,
                now: t(now),
                refusals_before: &BTreeMap::new(),
                clock: None,
            },
        )
        .await
        .unwrap();
        (b.report, String::from_utf8(b.json).unwrap())
    }

    async fn the_session(&self) -> c::OfflineSessionTiming {
        let (r, _) = self.report("2026-12-22T12:00:00Z").await;
        assert_eq!(r.offline_sessions.len(), 1, "{:?}", r.offline_sessions);
        r.offline_sessions[0].clone()
    }
}

fn snapshot(online: bool) -> StatusSnapshot {
    StatusSnapshot {
        open_shift: true,
        online,
        last_signer: "Петренко".into(),
    }
}

/// A tax service that takes the whole backlog (BEGIN, SELL, RETURN) and the END.
fn takes_all() -> StubDpsChannel {
    let sfn = |i: usize| format!("DPS-DRAIN-{i}");
    StubDpsChannel::with_queue((0..4).map(|i| Ok(ack(&sfn(i)))).collect())
        .with_last_chk_queue((0..4).map(|i| Ok(kvt1(&sfn(i)))).collect())
}

fn docs(list: &[(&str, &str, u64)]) -> Vec<c::SessionDocCount> {
    list.iter()
        .map(|(t, s, n)| c::SessionDocCount {
            doc_type: t.to_string(),
            state: s.to_string(),
            count: *n,
        })
        .collect()
}

// ── the moments ──────────────────────────────────────────────────────────────────────────────

/// The link refused, a sale and a return offline, two probes in vain, the link back, the drain:
/// every moment is the row's that proves it, in the order of the outage; the documents are
/// counted with the session's own BEGIN and END; nothing of a receipt or a cashier is in the
/// report. The session stays in the reports for 24 hours after its end — and in one whose period
/// it ended in, however late that report is made — and no longer.
#[tokio::test]
async fn an_outage_is_reported_with_the_moment_of_every_stage() {
    let rig = rig().await;
    rig.sell_and_return_in_an_outage().await;
    for answer in [
        Err(DpsError::Transport("connection refused".into())),
        Ok(snapshot(false)),
    ] {
        assert!(matches!(
            rig.probe(answer).await,
            TickOutcome::Failed { .. }
        ));
    }
    assert!(matches!(
        rig.probe(Ok(snapshot(true))).await,
        TickOutcome::Success { .. }
    ));
    assert_eq!(rig.mode().await, "GOING_ONLINE");
    let ScheduledDrainOutcome::Ran(summary) = rig.drain(takes_all()).await else {
        panic!("the first drain runs");
    };
    assert!(summary.finalized());
    assert_eq!(rig.mode().await, "ONLINE");
    rig.spread().await;

    let s = rig.the_session().await;
    assert_eq!(s.register_ordinal, 1);
    assert_eq!(
        s.session,
        rig.text("SELECT lower(hex(offline_session_id)) FROM offline_sessions")
            .await
    );
    assert_eq!(s.state, "CLOSED");
    assert_eq!(s.ended_as.as_deref(), Some("CLOSED"));
    assert_eq!(
        s.opened_at,
        rig.row_at("MIN", "OFFLINE_SESSION_OPENED").await
    );
    assert_eq!(
        s.ended_at,
        rig.row_at("MIN", "OFFLINE_SESSION_CLOSED").await
    );
    assert_eq!(s.link_lost_at, rig.row_at("MIN", "AUTO_GO_OFFLINE").await);
    assert_eq!(s.went_offline_by.as_deref(), Some("auto"));
    assert_eq!(s.probes_failed, Some(2));
    assert_eq!(
        s.last_failed_probe_at,
        rig.row_at("MAX", "RETURN_ONLINE_PROBE_FAILED").await
    );
    assert_eq!(
        s.link_detected_at,
        rig.row_at("MIN", "RETURN_ONLINE_PROBE_SUCCESS").await,
        "the link was found by the first successful probe"
    );
    assert_eq!(s.returned_by.as_deref(), Some("probe"));
    assert_eq!(s.operator_go_online_at, None);
    assert_eq!(
        s.drain_started_at,
        Some(
            rig.text(
                "SELECT replace(tt.started_at, ' ', 'T') || 'Z' FROM transport_trace tt \
                 JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
                 WHERE fd.doc_type = 'OFFLINE_SESSION_BEGIN'"
            )
            .await
        ),
        "the drain began with the send of the session's BEGIN"
    );
    assert_eq!(
        s.drain_finished_at,
        rig.row_at("MAX", "STAGE_FINALIZE_ACK").await,
        "the drain finished when the session's END was accepted"
    );
    assert_eq!(
        s.node_online_at,
        rig.row_at("MIN", "OFFLINE_DRAIN_COMPLETED").await
    );
    // RFC 3339, UTC, whole seconds: the texts sort as the moments do.
    let order = [
        &s.opened_at,
        &s.link_detected_at,
        &s.drain_started_at,
        &s.drain_finished_at,
        &s.node_online_at,
    ];
    assert!(
        order.iter().all(|m| m.is_some()) && order.windows(2).all(|w| w[0] <= w[1]),
        "the stages follow one another: {order:?}"
    );
    assert_eq!(
        s.documents,
        docs(&[
            ("OFFLINE_SESSION_BEGIN", "ACK", 1),
            ("OFFLINE_SESSION_END", "ACK", 1),
            ("RETURN", "ACK", 1),
            ("SELL", "ACK", 1),
        ])
    );
    assert_eq!(
        (s.drain_interrupts, s.drain_passes_partial, s.held),
        (0, 0, false)
    );
    let (_, json) = rig.report("2026-12-22T12:00:00Z").await;
    for never in ["Test item", CASHIER, "Петренко", "connection refused"] {
        assert!(!json.contains(never), "{never} is in the report");
    }

    // How long it is sent. It ended before 04:00 on the 22nd (a minute per row).
    rig.sql(
        "UPDATE offline_sessions SET opened_at = '2026-12-22T01:00:00Z', \
         closed_at = '2026-12-22T02:00:00Z'",
    )
    .await;
    let sent = |period_from: &'static str, now: &'static str| {
        let rig = &rig;
        async move {
            store::meta_set(rig.db(), prro::telemetry::META_PERIOD_FROM, period_from)
                .await
                .unwrap();
            rig.report(now).await.0.offline_sessions.len()
        }
    };
    assert_eq!(
        sent("2026-12-23T01:30:00Z", "2026-12-23T01:45:00Z").await,
        1,
        "ended 23 h 45 min ago, in an earlier period: still sent (a report may have been lost)"
    );
    assert_eq!(
        sent("2026-12-23T02:00:00Z", "2026-12-23T02:15:00Z").await,
        0,
        "ended more than 24 hours ago, in an earlier period: no longer sent"
    );
    assert_eq!(
        sent("2026-12-22T01:45:00Z", "2026-12-24T09:00:00Z").await,
        1,
        "ended in this report's own period, however long that is"
    );
}

/// A session still open is in every report, with what has not happened yet absent — not null, not
/// zero — whatever the report's period.
#[tokio::test]
async fn an_open_session_is_reported_without_the_stages_not_reached() {
    let rig = rig().await;
    rig.sell_and_return_in_an_outage().await;
    rig.spread().await;
    store::meta_set(
        rig.db(),
        prro::telemetry::META_PERIOD_FROM,
        "2026-12-30T00:00:00Z",
    )
    .await
    .unwrap();
    let (r, json) = rig.report("2026-12-30T00:15:00Z").await;
    assert_eq!(r.offline_sessions.len(), 1);
    let s = &r.offline_sessions[0];
    assert_eq!(s.state, "OPEN");
    assert_eq!(
        s.opened_at,
        rig.row_at("MIN", "OFFLINE_SESSION_OPENED").await
    );
    assert_eq!(s.link_lost_at, rig.row_at("MIN", "AUTO_GO_OFFLINE").await);
    assert_eq!(s.probes_failed, Some(0), "known: none yet");
    for absent in [
        &s.ended_at,
        &s.ended_as,
        &s.last_failed_probe_at,
        &s.link_detected_at,
        &s.returned_by,
        &s.operator_go_online_at,
        &s.drain_started_at,
        &s.drain_finished_at,
        &s.node_online_at,
    ] {
        assert_eq!(*absent, None, "{s:?}");
    }
    assert_eq!(
        s.documents,
        docs(&[
            ("OFFLINE_SESSION_BEGIN", "OFFLINE_LOCAL_ACK", 1),
            ("RETURN", "OFFLINE_LOCAL_ACK", 1),
            ("SELL", "OFFLINE_LOCAL_ACK", 1),
        ])
    );
    assert!(!json.contains("link_detected_at"), "absent, not null");
}

/// An operator's commands are told from the gateway's own moves: who took the register offline,
/// who brought it back — and then no moment at which the link was found.
#[tokio::test]
async fn an_operators_go_offline_and_go_online_are_named_as_the_operators() {
    let rig = rig().await;
    prro::admin::go_offline(rig.db(), FN, "net drop")
        .await
        .unwrap();
    rig.sell_and_return_in_an_outage().await;
    prro::admin::go_online(rig.db(), FN, "net back")
        .await
        .unwrap();
    rig.drain(takes_all()).await;
    rig.spread().await;
    let s = rig.the_session().await;
    assert_eq!(s.link_lost_at, rig.row_at("MIN", "ADMIN_GO_OFFLINE").await);
    assert_eq!(s.went_offline_by.as_deref(), Some("operator"));
    assert_eq!(s.returned_by.as_deref(), Some("operator"));
    assert_eq!(
        s.operator_go_online_at,
        rig.row_at("MIN", "ADMIN_GO_ONLINE").await
    );
    assert_eq!(s.link_detected_at, None);
    assert_eq!(s.ended_as.as_deref(), Some("CLOSED"));
}

/// READER ONLY: the `OFFLINE_DRAIN_INTERRUPTED` row is inserted by hand, in the shape the
/// unmerged branch `feat/drain-interrupted` writes it (`drain_interrupt::interrupt`) — on `main`
/// nothing writes it yet. An interrupted drain is counted for the session its row names, and a
/// partial pass (`OFFLINE_DRAIN_PARTIAL`, its row by hand too) is counted apart from it; another
/// session's rows count for neither. A send with no answer in the drain leaves the session with a
/// held document, its delivery begun and not finished.
#[tokio::test]
async fn an_interrupted_drain_is_counted_apart_from_a_partial_pass_and_a_held_document_is_told() {
    let rig = rig().await;
    rig.sell_and_return_in_an_outage().await;
    rig.probe(Ok(snapshot(true))).await;
    assert!(!rig.the_session().await.held, "nothing sent yet");
    rig.drain(StubDpsChannel::new(Err(DpsError::Transport(
        "no answer".into(),
    ))))
    .await;
    let session = rig
        .text("SELECT lower(hex(offline_session_id)) FROM offline_sessions")
        .await;
    let partial_before = rig.the_session().await.drain_passes_partial;
    let other = "ff".repeat(16);
    for (event, key, sid, times) in [
        (
            "OFFLINE_DRAIN_INTERRUPTED",
            "offline_session_id",
            &session,
            2,
        ),
        ("OFFLINE_DRAIN_INTERRUPTED", "offline_session_id", &other, 1),
        ("OFFLINE_DRAIN_PARTIAL", "session_id", &session, 1),
        ("OFFLINE_DRAIN_PARTIAL", "session_id", &other, 1),
    ] {
        for _ in 0..times {
            let payload = if event == "OFFLINE_DRAIN_INTERRUPTED" {
                serde_json::json!({
                    "fiscal_number": FN,
                    "cause": "lastchk_unreachable",
                    "mode_from": "GOING_ONLINE",
                    "mode_to": "OFFLINE",
                    key: sid,
                    "session_from": "DRAINING",
                    "held_reservation_id": null,
                    "held_document_id": null,
                })
            } else {
                serde_json::json!({ "fiscal_number": FN, key: sid, "outcome": "PARTIAL" })
            };
            sqlx::query(
                "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, \
                 event_payload_json) VALUES ('node_state', ?, ?, 'WARNING', ?)",
            )
            .bind(FN)
            .bind(event)
            .bind(payload.to_string())
            .execute(rig.db())
            .await
            .unwrap();
        }
    }
    let s = rig.the_session().await;
    assert_eq!(s.drain_interrupts, 2, "the session's own interrupts");
    assert_eq!(
        s.drain_passes_partial,
        partial_before + 1,
        "a partial pass is no interrupt"
    );
    assert!(s.held, "a send with no answer: {s:?}");
    assert!(s.drain_started_at.is_some());
    assert_eq!(s.drain_finished_at, None);
    assert_eq!(s.ended_at, None);
}

/// READER ONLY from here to the next heading: the rows are set by hand.
///
/// The operator's go-online and the probe's success may both stand in one session (the drain gave
/// up in between): the register was brought back by the one that came first.
#[tokio::test]
async fn the_first_of_the_probe_and_the_operator_brought_the_register_back() {
    let rig = rig().await;
    rig.sell_and_return_in_an_outage().await;
    let operator = format!(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity) \
         VALUES ('fn', '{FN}', 'ADMIN_GO_ONLINE', 'INFO')"
    );
    let probe = format!(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity) \
         VALUES ('node_state', '{FN}', 'RETURN_ONLINE_PROBE_SUCCESS', 'INFO')"
    );
    rig.sql(&operator).await;
    rig.sql(&probe).await;
    let s = rig.the_session().await;
    assert!(s.operator_go_online_at.is_some() && s.link_detected_at.is_some());
    assert_eq!(s.returned_by.as_deref(), Some("operator"));

    rig.sql("DELETE FROM audit_log WHERE event_type = 'ADMIN_GO_ONLINE'")
        .await;
    rig.sql(&operator).await;
    let s = rig.the_session().await;
    assert!(s.operator_go_online_at.is_some() && s.link_detected_at.is_some());
    assert_eq!(s.returned_by.as_deref(), Some("probe"));
}

/// A finished session that lacks a row: without an END its drain finished with the last of its own
/// documents — if it was CLOSED, for an ABORTED one had no whole backlog accepted; without its
/// ending row nobody knows where its span ends, and what needs the span is absent.
#[tokio::test]
async fn a_finished_session_that_lacks_a_row_says_only_what_the_others_prove() {
    let rig = rig().await;
    rig.sell_and_return_in_an_outage().await;
    rig.probe(Ok(snapshot(true))).await;
    rig.drain(takes_all()).await;
    rig.spread().await;
    let the_end_accepted = rig.row_at("MAX", "STAGE_FINALIZE_ACK").await;
    assert_eq!(rig.the_session().await.drain_finished_at, the_end_accepted);

    // The END is no longer to be found by the request id the drain derives for it.
    rig.sql(
        "UPDATE fiscal_documents SET request_id = randomblob(16) \
         WHERE doc_type = 'OFFLINE_SESSION_END'",
    )
    .await;
    let the_last_of_its_own = rig
        .text(
            "SELECT replace(created_at, ' ', 'T') || 'Z' FROM audit_log \
             WHERE event_type = 'STAGE_FINALIZE_ACK' ORDER BY audit_id DESC LIMIT 1 OFFSET 1",
        )
        .await;
    assert_ne!(the_end_accepted.as_ref(), Some(&the_last_of_its_own));
    let s = rig.the_session().await;
    assert_eq!(s.state, "CLOSED");
    assert_eq!(s.drain_finished_at, Some(the_last_of_its_own));

    rig.sql(
        "UPDATE offline_sessions SET state = 'ABORTED', aborted_at = closed_at, closed_at = NULL",
    )
    .await;
    let s = rig.the_session().await;
    assert_eq!(s.ended_as.as_deref(), Some("ABORTED"));
    assert_eq!(s.drain_finished_at, None);

    assert_eq!(s.probes_failed, Some(0), "its span is known");
    assert!(s.link_detected_at.is_some());
    rig.sql("DELETE FROM audit_log WHERE event_type = 'OFFLINE_SESSION_CLOSED'")
        .await;
    let s = rig.the_session().await;
    assert_eq!(s.probes_failed, None, "its span is not known");
    assert_eq!(s.link_detected_at, None);
}

// ── a report when a register's node mode changes ─────────────────────────────────────────────

/// The node modes of the reports waiting in the queue (nothing takes them: the address refuses),
/// oldest first.
fn queued_modes(rig: &Rig) -> Vec<String> {
    queue::list(&rig.handle.queue_dir)
        .iter()
        .map(|q| {
            let r: c::Report = serde_json::from_slice(&std::fs::read(&q.path).unwrap()).unwrap();
            r.registers[0].node_mode.clone()
        })
        .collect()
}

async fn set_mode(rig: &Rig, mode: &str) {
    rig.sql(&format!("UPDATE node_state SET mode = '{mode}'"))
        .await;
}

/// A runner with consent on, its first report made at `t0`.
async fn reporting(rig: &Rig, t0: DateTime<Utc>) -> Runner {
    consent::set_level(rig.db(), 1, true, &rig.handle.queue_dir, "test")
        .await
        .unwrap();
    let mut r = Runner::new(rig.db().clone(), rig.handle.clone());
    assert!(r.tick_at(t0).await.unwrap().queued, "the first report");
    r
}

#[tokio::test]
async fn a_node_mode_change_brings_a_report_without_waiting_for_the_timer() {
    let rig = rig().await;
    let t0 = t("2026-12-22T09:00:00Z");
    let at = |s: i64| t0 + chrono::Duration::seconds(s);
    let mut r = reporting(&rig, t0).await;
    assert!(
        !r.tick_at(at(300)).await.unwrap().queued,
        "nothing changed: the next report is the timer's (900 s)"
    );
    set_mode(&rig, "OFFLINE").await;
    assert!(
        r.tick_at(at(305)).await.unwrap().queued,
        "the mode changed: a report at once"
    );
    assert!(
        !r.tick_at(at(500)).await.unwrap().queued,
        "one change, one report"
    );
    assert_eq!(queued_modes(&rig), ["ONLINE", "OFFLINE"]);
}

#[tokio::test]
async fn two_mode_changes_inside_the_gap_bring_one_report_after_it_with_the_last_mode() {
    let rig = rig().await;
    let t0 = t("2026-12-22T09:00:00Z");
    let at = |s: i64| t0 + chrono::Duration::seconds(s);
    let mut r = reporting(&rig, t0).await;
    for (s, mode) in [(10, "OFFLINE"), (20, "GOING_ONLINE")] {
        set_mode(&rig, mode).await;
        assert!(
            !r.tick_at(at(s)).await.unwrap().queued,
            "{s} s after the last report: inside the gap, no report"
        );
    }
    assert!(!r.tick_at(at(59)).await.unwrap().queued, "59 s: not yet");
    assert!(
        r.tick_at(at(60)).await.unwrap().queued,
        "the gap has passed: the last change goes"
    );
    assert!(!r.tick_at(at(130)).await.unwrap().queued, "and only once");
    assert_eq!(queued_modes(&rig), ["ONLINE", "GOING_ONLINE"]);
}
