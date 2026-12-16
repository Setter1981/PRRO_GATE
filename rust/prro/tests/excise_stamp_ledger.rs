//! The excise stamp ledger (`excise_stamp_marks`, migration 055; operator decisions 2026-12-16),
//! step S1 — record and observe, NEVER refuse, delay or fail a receipt.
//!
//! A stamp is scanned once in its life. A SALE carrying a stamp an EARLIER receipt holds is a
//! resale: S1 issues it as before and writes one `EXCISE_STAMP_RESALE_OBSERVED` row naming the
//! earlier receipt (the next step refuses it). The scope is every register of the gateway of the
//! same mode — test and production registers never see each other's stamps. A RETURN carrying a
//! stamp releases it (a return is never judged); a return without one releases nothing. Whether a
//! sale still holds its stamps follows its document's state (`fiscal_documents::holds`).
//!
//! Over the ONE production write path (`InlineWritePath` — every stage, real migrated databases)
//! with three registers — two test ones and a production one — and a stub tax service that
//! accepts every document (nothing contacts a real server). Requests enter the inbox in their
//! converted (signer) shape, so a stamp list the ingress would refuse (a stamp twice, one of 100
//! characters) reaches the ledger as stored history would.
//!
//! Where a document's later fate is not this slice's code path (a reject before `SENT`, a rest in
//! `ERROR_RETRYABLE`, the `NotAcceptedOffline` rollback), the test issues the receipt for real
//! and then puts its row in the state that fate leaves — the ledger itself is never touched: that
//! is the point (the hold follows the state).

#![allow(dead_code)]

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::invariant_scan::{scan, Violation};
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::excise_stamp_marks::{self, HeldBy};
use prro::db::repositories::fiscal_documents::{self, holds};
use prro::db::repositories::ingress_inbox::{
    self as inbox, InboxInsertOutcome, InboxRow, NewInboxEntry,
};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::db::tx::with_immediate;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::replay::{resolve_replay, ReplayResolution};
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_acquire::{
    EXCISE_STAMP_LEDGER_FAILED, EXCISE_STAMP_RESALE_OBSERVED,
};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::{DpsError, GrpcDpsChannel, RawSendObservation};

use common::det_signing_ctx_for;

/// Two test registers and a production one.
const A: &str = "4000000561";
const B: &str = "4000000562";
const P: &str = "4000000563";
const DRIVER: &str = "drv-excise";
const TS: &str = "2026-07-07T12:00:00Z";
const CLOCK: &str = "2026-07-07T12:30:00Z";
const TOTAL: i64 = 15000;
const S1: &str = "ABCD000001";
const S2: &str = "ABCD000002";
const S3: &str = "ABCD000003";
const S4: &str = "ABCD000004";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

fn cashier(fiscal_number: &str) -> String {
    format!("cashier-{}", &fiscal_number[7..])
}

// ── the tax service ─────────────────────────────────────────────────────────

/// Accepts every document (`send_chk` → a fresh fiscal number, `last_chk` → the last one) —
/// until `cut`: then every send goes to `wire`, a real gRPC channel aimed at a relay that closes
/// each connection at once (a send that provably never left).
struct Tax {
    sent: AtomicUsize,
    last: Mutex<String>,
    cut: AtomicBool,
    wire: Option<GrpcDpsChannel>,
}

impl Tax {
    fn accept(&self) -> Result<CheckAck, DpsError> {
        let n = self.sent.fetch_add(1, Ordering::SeqCst);
        let id = format!("SFN-{n:05}");
        *self.last.lock().unwrap() = id.clone();
        Ok(CheckAck {
            id,
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    fn is_cut(&self) -> bool {
        self.cut.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsChannel for Tax {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        match (&self.wire, self.is_cut()) {
            (Some(wire), true) => wire.send_chk(e).await,
            _ => self.accept(),
        }
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        match (&self.wire, self.is_cut()) {
            (Some(wire), true) => wire.send_chk_observed(e).await,
            _ => {
                let legacy = self.accept();
                let observation = prro::transports::dps::dto::observe_faithful_from_legacy(&legacy);
                (legacy, observation)
            }
        }
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: self.last.lock().unwrap().clone(),
            id_sign: vec![],
            data_sign: vec![0xA5; 64],
        })
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: "PING".into(),
            id_sign: vec![],
            data_sign: vec![],
        })
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: false,
            online: true,
            last_signer: "stub".into(),
        })
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Internal("stub: info_rro not scripted".into()))
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal("stub: no offline codes".into()))
    }
}

/// The connection probe always passes: a failure hits the send itself.
struct Up;

#[async_trait]
impl DpsReachability for Up {
    async fn reachable(&self, _timeout: Duration) -> bool {
        true
    }
}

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

/// A relay that accepts every TCP connection and closes it at once.
async fn accept_and_close_relay() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    addr
}

// ── the gateway ─────────────────────────────────────────────────────────────

struct Gate {
    _dir: tempfile::TempDir,
    app: App,
    wp: Arc<dyn WritePathEntry>,
    tax: Arc<Tax>,
    idem: AtomicUsize,
}

/// The gateway with registers A, B (test) and P (production), each with its shift opened
/// online. `wire` — where a cut link sends (see [`Tax`]).
async fn gate_with(wire: Option<String>) -> Gate {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("excise.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
         secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8446\"\n"
    );
    let app = App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap();
    for (fiscal_number, fiscal_mode) in [
        (A, FiscalMode::Test),
        (B, FiscalMode::Test),
        (P, FiscalMode::Prod),
    ] {
        fn_cfg::insert(
            app.db(),
            &fn_cfg::NewFnConfig {
                fiscal_number: fiscal_number.into(),
                tax_number: "12345678".into(),
                vat_payer_inn: None,
                fiscal_mode,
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
                operator_id: cashier(fiscal_number),
                fiscal_number: fiscal_number.into(),
                name: "Cashier".into(),
                key_path: "/tmp/excise.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").unwrap(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
             next_lnd, backend_profile_id, transport_profile_id) VALUES (?, ?, ?, NULL, 1, 'b', 't')",
        )
        .bind(fiscal_number)
        .bind(NodeMode::Online.as_str())
        .bind(ShiftState::Closed.as_str())
        .execute(app.db())
        .await
        .unwrap();
    }
    let tax = Arc::new(Tax {
        sent: AtomicUsize::new(0),
        last: Mutex::new(String::new()),
        cut: AtomicBool::new(false),
        wire: wire.map(|w| GrpcDpsChannel::connect_lazy(&w, Duration::from_secs(5)).unwrap()),
    });
    let registry = BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        tax.clone() as Arc<dyn DpsChannel>,
        &FixtureLoader,
    )
    .await
    .unwrap();
    let wp: Arc<dyn WritePathEntry> = Arc::new(
        InlineWritePath::new_with_clock(
            app.clone(),
            Arc::new(registry),
            Arc::new(FixedClock::from_rfc3339(CLOCK)),
        )
        .with_reachability(Arc::new(Up)),
    );
    let gate = Gate {
        _dir: dir,
        app,
        wp,
        tax,
        idem: AtomicUsize::new(0),
    };
    for fiscal_number in [A, B, P] {
        let (_, r) = gate
            .serve(entry(
                fiscal_number,
                "SHIFT_OPEN",
                r#"{"opening_sum_kop":0}"#,
                &format!("open-{fiscal_number}"),
                None,
            ))
            .await;
        assert_eq!(r.expect("the shift opens").document_state, DocState::Ack);
    }
    gate
}

async fn gate() -> Gate {
    gate_with(None).await
}

fn entry(
    fiscal_number: &str,
    op: &str,
    payload: &str,
    idem: &str,
    total: Option<i64>,
) -> NewInboxEntry {
    NewInboxEntry {
        request_id: *RequestId::new().as_bytes(),
        fiscal_number: fiscal_number.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key: idem.into(),
        payload_json: payload.into(),
        payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
        correlation_id: None,
        signed_by_cashier_id: Some(cashier(fiscal_number)),
        driver_id: Some(DRIVER.into()),
        business_ts: Some(TS.into()),
        total_sum_kop: total,
    }
}

/// A one-line receipt (150.00 in cash) whose line carries `stamps` (no `excise_stamps` key when
/// there are none — the converted shape of a line without stamps).
fn receipt(stamps: &[&str]) -> String {
    let stamps = if stamps.is_empty() {
        String::new()
    } else {
        format!(
            r#","excise_stamps":{}"#,
            serde_json::to_string(stamps).unwrap()
        )
    };
    format!(
        r#"{{"items":[{{"code":"item-1","name":"Wine","price_kop":{TOTAL},"quantity_thousandths":1000,"sum_kop":{TOTAL}{stamps}}}],"payments":[{{"name":"Cash","sum_kop":{TOTAL},"type_code":"0"}}]}}"#
    )
}

impl Gate {
    fn db(&self) -> &SqlitePool {
        self.app.db()
    }

    async fn serve(&self, e: NewInboxEntry) -> (InboxRow, Result<FiscalOutcome, FiscalError>) {
        let row = match inbox::insert(self.db(), &e).await.unwrap() {
            InboxInsertOutcome::Created(row) => row,
            other => panic!("expected a fresh inbox row, got {other:?}"),
        };
        let r = self.wp.fiscalize(&row).await;
        (row, r)
    }

    /// Issue `op` (`SELL` / `RETURN`) of a receipt carrying `stamps` on `fiscal_number`; the
    /// request id of its document.
    async fn issue(&self, fiscal_number: &str, op: &str, stamps: &[&str]) -> [u8; 16] {
        let n = self.idem.fetch_add(1, Ordering::SeqCst);
        let (row, r) = self
            .serve(entry(
                fiscal_number,
                op,
                &receipt(stamps),
                &format!("{op}-{n}"),
                Some(TOTAL),
            ))
            .await;
        let out =
            r.unwrap_or_else(|e| panic!("{op} {stamps:?} on {fiscal_number} is issued: {e:?}"));
        assert!(
            matches!(
                out.document_state,
                DocState::Ack | DocState::OfflineLocalAck
            ),
            "{op} on {fiscal_number}: {:?}",
            out.document_state
        );
        row.request_id
    }

    async fn sell(&self, fiscal_number: &str, stamps: &[&str]) -> [u8; 16] {
        self.issue(fiscal_number, "SELL", stamps).await
    }

    async fn take_back(&self, fiscal_number: &str, stamps: &[&str]) -> [u8; 16] {
        self.issue(fiscal_number, "RETURN", stamps).await
    }

    /// The register works offline (DPS offline codes seeded, the operator's go-offline).
    async fn go_offline(&self, fiscal_number: &str) {
        let codes: Vec<String> = (0..8)
            .map(|i| format!("{fiscal_number}-CODE-{i}"))
            .collect();
        prro::admin::seed_dps_offline_codes(self.db(), fiscal_number, &codes)
            .await
            .expect("codes");
        prro::admin::go_offline(self.db(), fiscal_number, "excise stamp ledger test")
            .await
            .expect("offline");
    }

    /// Put the document of `request_id` in `state` — the row a later fate (a reject, a parked
    /// retry, the rollback) leaves; the ledger is not touched.
    async fn leave_in(&self, request_id: &[u8; 16], state: &str) {
        let n = sqlx::query("UPDATE fiscal_documents SET state = ? WHERE request_id = ?")
            .bind(state)
            .bind(&request_id[..])
            .execute(self.db())
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(n, 1);
    }
}

// ── reading the ledger ───────────────────────────────────────────────────────

/// `(mark_id, stamp, kind, scope, fiscal_number, admitted_over_mark_id)` of the marks of the
/// document minted for `request_id`.
type DocMark = (i64, String, String, String, String, Option<i64>);

async fn marks_of(pool: &SqlitePool, request_id: &[u8; 16]) -> Vec<DocMark> {
    sqlx::query_as(
        "SELECT m.mark_id, m.stamp, m.kind, m.scope, m.fiscal_number, m.admitted_over_mark_id \
         FROM excise_stamp_marks m JOIN fiscal_documents d ON d.document_id = m.document_id \
         WHERE d.request_id = ? ORDER BY m.mark_id",
    )
    .bind(&request_id[..])
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn all_marks(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM excise_stamp_marks")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn doc_state(pool: &SqlitePool, request_id: &[u8; 16]) -> String {
    sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE request_id = ?")
        .bind(&request_id[..])
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn doc_hex(pool: &SqlitePool, request_id: &[u8; 16]) -> String {
    sqlx::query_scalar("SELECT lower(hex(document_id)) FROM fiscal_documents WHERE request_id = ?")
        .bind(&request_id[..])
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn lnd_of(pool: &SqlitePool, request_id: &[u8; 16]) -> i64 {
    sqlx::query_scalar("SELECT lnd FROM fiscal_documents WHERE request_id = ?")
        .bind(&request_id[..])
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The payloads of the rows of `event`, oldest first, with their severity and register.
async fn rows_of(pool: &SqlitePool, event: &str) -> Vec<(String, String, Value)> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT severity, entity_id, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(sev, entity, p)| {
            (
                sev,
                entity,
                serde_json::from_str(&p).expect("a JSON payload"),
            )
        })
        .collect()
}

async fn observations(pool: &SqlitePool) -> Vec<Value> {
    rows_of(pool, EXCISE_STAMP_RESALE_OBSERVED)
        .await
        .into_iter()
        .map(|(_, _, p)| p)
        .collect()
}

async fn holder(pool: &SqlitePool, scope: FiscalMode, stamp: &str) -> Option<HeldBy> {
    let stamp = stamp.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            excise_stamp_marks::holding_mark_tx(tx, scope, &stamp)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap()
}

async fn holder_mark(pool: &SqlitePool, scope: FiscalMode, stamp: &str) -> Option<i64> {
    holder(pool, scope, stamp).await.map(|h| h.mark_id)
}

/// The scan's excise findings only.
async fn excise_violations(pool: &SqlitePool) -> Vec<Violation> {
    scan(pool)
        .await
        .unwrap()
        .into_iter()
        .filter(|v| {
            matches!(
                v,
                Violation::ExciseStampNotMarked { .. }
                    | Violation::ExciseMarkNotInPayload { .. }
                    | Violation::ExciseMarkMismatch { .. }
            )
        })
        .collect()
}

fn mark_ids(marks: &[DocMark]) -> Vec<i64> {
    marks.iter().map(|m| m.0).collect()
}

// ── the marks ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_sale_marks_each_of_its_stamps_once_and_a_return_marks_them_returned() {
    let g = gate().await;
    let sale = g.sell(A, &[S1, S2, S1]).await;
    let sold = marks_of(g.db(), &sale).await;
    assert_eq!(
        sold.iter()
            .map(|m| (m.1.as_str(), m.2.as_str(), m.3.as_str(), m.4.as_str(), m.5))
            .collect::<Vec<_>>(),
        vec![(S1, "SOLD", "test", A, None), (S2, "SOLD", "test", A, None)],
        "one SOLD mark per distinct stamp, in the register's scope"
    );
    let back = g.take_back(A, &[S1]).await;
    let returned = marks_of(g.db(), &back).await;
    assert_eq!(
        returned
            .iter()
            .map(|m| (m.1.as_str(), m.2.as_str(), m.5))
            .collect::<Vec<_>>(),
        vec![(S1, "RETURNED", None)]
    );
    assert_eq!(all_marks(g.db()).await, 3);
    assert_eq!(
        holder_mark(g.db(), FiscalMode::Test, S1).await,
        None,
        "returned"
    );
    assert_eq!(
        holder_mark(g.db(), FiscalMode::Test, S2).await,
        Some(sold[1].0),
        "held by its sale"
    );
    assert!(
        observations(g.db()).await.is_empty(),
        "a return is never judged"
    );
    assert!(rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await.is_empty());
    prro::db::invariant_scan::assert_clean(g.db()).await;
}

#[tokio::test]
async fn a_receipt_without_stamps_writes_no_mark_and_no_row() {
    let g = gate().await;
    g.sell(A, &[]).await;
    g.take_back(A, &[]).await;
    assert_eq!(all_marks(g.db()).await, 0);
    assert!(observations(g.db()).await.is_empty());
    assert!(rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await.is_empty());
    prro::db::invariant_scan::assert_clean(g.db()).await;
}

#[tokio::test]
async fn a_replay_of_the_same_request_writes_nothing_twice() {
    let g = gate().await;
    let e = entry(A, "SELL", &receipt(&[S1]), "the-sale", Some(TOTAL));
    let replayed = entry(A, "SELL", &receipt(&[S1]), "the-sale", Some(TOTAL));
    let (row, r) = g.serve(e).await;
    assert_eq!(r.expect("issued").document_state, DocState::Ack);
    assert_eq!(all_marks(g.db()).await, 1);
    // The client sends it again (same key, same payload): answered from the ledger.
    match inbox::insert(g.db(), &replayed).await.unwrap() {
        InboxInsertOutcome::Replay(again) => match resolve_replay(&again, g.db()).await.unwrap() {
            ReplayResolution::Completed(_) => {}
            other => panic!("the replay answers the receipt, got {other:?}"),
        },
        other => panic!("expected a replay, got {other:?}"),
    }
    // A worker driving the finished row again finds nothing to do.
    let _ = g.wp.fiscalize(&row).await;
    assert_eq!(all_marks(g.db()).await, 1, "nothing written twice");
    assert!(
        observations(g.db()).await.is_empty(),
        "nor observed as a resale"
    );
    prro::db::invariant_scan::assert_clean(g.db()).await;
}

// ── a resale is issued and observed ─────────────────────────────────────────

#[tokio::test]
async fn a_second_sale_of_a_stamp_is_issued_and_names_the_earlier_receipt() {
    let g = gate().await;
    let first = g.sell(A, &[S1]).await;
    let first_mark = marks_of(g.db(), &first).await[0].0;

    // The same register sells it again, with a new stamp beside it.
    let second = g.sell(A, &[S1, S2]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 1, "one row per receipt: {obs:#?}");
    assert_eq!(obs[0]["fn"], A);
    assert_eq!(obs[0]["lnd"], lnd_of(g.db(), &second).await);
    assert_eq!(obs[0]["business_ts"], TS);
    assert_eq!(
        obs[0]["stamps"],
        serde_json::json!([{
            "stamp": S1,
            "earlier_mark_id": first_mark,
            "earlier_fiscal_number": A,
            "earlier_lnd": lnd_of(g.db(), &first).await,
            "earlier_state": "ACK",
            "earlier_offline": false,
            "earlier_business_ts": TS,
        }]),
        "only the resold stamp, with the earlier receipt"
    );
    let (sev, entity, _) = rows_of(g.db(), EXCISE_STAMP_RESALE_OBSERVED)
        .await
        .remove(0);
    assert_eq!((sev.as_str(), entity.as_str()), ("WARNING", A));
    let second_marks = marks_of(g.db(), &second).await;
    assert_eq!(
        second_marks
            .iter()
            .map(|m| (m.1.as_str(), m.5))
            .collect::<Vec<_>>(),
        vec![(S1, Some(first_mark)), (S2, None)],
        "admitted over the holding mark — observation only"
    );
    // The newest holding sale holds it now.
    assert_eq!(
        holder_mark(g.db(), FiscalMode::Test, S1).await,
        Some(second_marks[0].0)
    );

    // Another register of the same mode sells it: observed, naming register A's latest receipt.
    let third = g.sell(B, &[S1]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 2);
    assert_eq!(obs[1]["fn"], B);
    assert_eq!(obs[1]["stamps"][0]["earlier_fiscal_number"], A);
    assert_eq!(
        obs[1]["stamps"][0]["earlier_lnd"],
        lnd_of(g.db(), &second).await
    );
    assert_eq!(marks_of(g.db(), &third).await[0].5, Some(second_marks[0].0));
    assert!(rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await.is_empty());
    prro::db::invariant_scan::assert_clean(g.db()).await;
}

#[tokio::test]
async fn test_and_production_registers_never_see_each_others_stamps() {
    let g = gate().await;
    g.sell(A, &[S1]).await;
    let prod = g.sell(P, &[S1]).await;
    assert!(observations(g.db()).await.is_empty(), "another scope");
    assert_eq!(marks_of(g.db(), &prod).await[0].3, "prod");
    // Each scope sees its own.
    g.sell(B, &[S1]).await;
    g.sell(P, &[S1]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 2);
    assert_eq!(
        (
            obs[0]["fn"].as_str(),
            obs[0]["stamps"][0]["earlier_fiscal_number"].as_str()
        ),
        (Some(B), Some(A))
    );
    assert_eq!(
        (
            obs[1]["fn"].as_str(),
            obs[1]["stamps"][0]["earlier_fiscal_number"].as_str()
        ),
        (Some(P), Some(P))
    );
    prro::db::invariant_scan::assert_clean(g.db()).await;
}

#[tokio::test]
async fn a_return_with_the_stamp_frees_it_and_one_without_frees_nothing() {
    let g = gate().await;
    // The bottle comes back with its stamp: free again.
    g.sell(A, &[S1]).await;
    g.take_back(A, &[S1]).await;
    g.sell(B, &[S1]).await;
    assert!(
        observations(g.db()).await.is_empty(),
        "returned with its stamp"
    );
    // An opened bottle comes back without its stamp: nothing is released.
    g.sell(A, &[S2]).await;
    let opened = g.take_back(A, &[]).await;
    assert!(marks_of(g.db(), &opened).await.is_empty());
    g.sell(B, &[S2]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 1, "{obs:#?}");
    assert_eq!(obs[0]["stamps"][0]["stamp"], S2);
    prro::db::invariant_scan::assert_clean(g.db()).await;
}

// ── which documents hold ────────────────────────────────────────────────────

/// `holds(state, origin)` over every state and both origins.
#[test]
fn which_states_hold_a_stamp() {
    use DocState::*;
    for (state, online, offline) in [
        (Prepared, true, true),
        (Signed, true, true),
        (Encrypted, true, true),
        (Sending, true, true),
        (Sent, true, true),
        (Kvt1, true, true),
        (Kvt2, true, true),
        (Ack, true, true),
        (OfflineLocalAck, true, true),
        (ErrorRetryable, true, true),
        (RequiresManualReconciliation, true, true),
        (Rejected, false, true),
        (Aborted, false, false),
        (Cancelled, false, false),
    ] {
        assert_eq!(holds(state, false), online, "{state:?}, online origin");
        assert_eq!(holds(state, true), offline, "{state:?}, offline origin");
    }
}

#[tokio::test]
async fn a_sale_never_issued_does_not_hold_and_one_that_may_still_be_does() {
    let g = gate().await;
    // Rejected before SENT (online): never a receipt.
    let rejected = g.sell(A, &[S1]).await;
    g.leave_in(&rejected, "REJECTED").await;
    // Aborted: never a receipt.
    let aborted = g.sell(A, &[S2]).await;
    g.leave_in(&aborted, "ABORTED").await;
    g.sell(B, &[S1, S2]).await;
    assert!(observations(g.db()).await.is_empty(), "nothing holds them");
    // Parked for a retry: it may still be issued — it holds.
    let parked = g.sell(A, &[S3]).await;
    g.leave_in(&parked, "ERROR_RETRYABLE").await;
    g.sell(B, &[S3]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0]["stamps"][0]["earlier_state"], "ERROR_RETRYABLE");
    assert_eq!(obs[0]["stamps"][0]["earlier_fiscal_number"], A);
    assert_eq!(excise_violations(g.db()).await, vec![]);
}

/// The read rule's "first row that COUNTS": a newer sale that was never issued neither hides an
/// older holding sale nor makes a freed stamp look held.
#[tokio::test]
async fn a_newer_aborted_sale_neither_hides_a_holder_nor_holds_a_freed_stamp() {
    let g = gate().await;
    let older = g.sell(A, &[S1]).await;
    let newer = g.sell(B, &[S1]).await;
    g.leave_in(&newer, "ABORTED").await;
    g.sell(A, &[S1]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 2, "B's sale and A's second: {obs:#?}");
    assert_eq!(
        obs[1]["stamps"][0]["earlier_lnd"],
        lnd_of(g.db(), &older).await,
        "the older holding sale, past the aborted one"
    );
    assert_eq!(obs[1]["stamps"][0]["earlier_fiscal_number"], A);

    g.sell(A, &[S2]).await;
    g.take_back(A, &[S2]).await;
    let resold = g.sell(B, &[S2]).await;
    g.leave_in(&resold, "ABORTED").await;
    g.sell(A, &[S2]).await;
    assert_eq!(
        observations(g.db()).await.len(),
        2,
        "returned, and the aborted sale after the return holds nothing"
    );
    assert_eq!(excise_violations(g.db()).await, vec![]);
}

#[tokio::test]
async fn offline_receipts_hold_and_only_the_cancelled_ones_are_freed_by_the_rollback() {
    let g = gate().await;
    g.go_offline(A).await;
    let held = g.sell(A, &[S1]).await;
    let successor_1 = g.sell(A, &[S2]).await;
    let successor_2 = g.sell(A, &[S3]).await;
    let rejected = g.sell(A, &[S4]).await;
    let by = holder(g.db(), FiscalMode::Test, S1).await.expect("held");
    assert_eq!(
        (by.state, by.offline_origin),
        (Some(DocState::OfflineLocalAck), true)
    );
    // The `NotAcceptedOffline` rollback: the held document goes to manual reconciliation, its
    // later successors are cancelled (re-rung to make them lawful — operator decision
    // 2026-12-16). The ledger is not touched.
    g.leave_in(&held, "REQUIRES_MANUAL_RECONCILIATION").await;
    g.leave_in(&successor_1, "CANCELLED").await;
    g.leave_in(&successor_2, "CANCELLED").await;
    // An offline receipt the tax service rejected: the customer has the paper receipt.
    g.leave_in(&rejected, "REJECTED").await;

    g.sell(B, &[S1, S2, S3, S4]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 1);
    let stamps = obs[0]["stamps"].as_array().unwrap();
    assert_eq!(
        stamps
            .iter()
            .map(|s| (
                s["stamp"].as_str().unwrap(),
                s["earlier_state"].as_str().unwrap(),
                s["earlier_offline"].as_bool().unwrap()
            ))
            .collect::<Vec<_>>(),
        vec![
            (S1, "REQUIRES_MANUAL_RECONCILIATION", true),
            (S4, "REJECTED", true),
        ],
        "the cancelled successors' stamps are free"
    );
    assert_eq!(excise_violations(g.db()).await, vec![]);
}

// ── a send that never left ───────────────────────────────────────────────────

/// An online sale whose send provably never left is aborted (`SENDING → ABORTED`) and the same
/// request is issued offline under its derived request id: one holding mark, and the re-issue is
/// not a resale of its own aborted original.
#[tokio::test]
async fn a_sale_reissued_offline_after_a_send_that_never_left_holds_its_stamp_once() {
    let relay = accept_and_close_relay().await;
    let g = gate_with(Some(format!("https://{relay}"))).await;
    let codes: Vec<String> = (0..5).map(|i| format!("{A}-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.db(), A, &codes)
        .await
        .expect("codes");
    g.tax.cut.store(true, Ordering::SeqCst);
    let original = g.sell(A, &[S1]).await;
    let derived = fiscal_documents::reissue_request_id(&original);
    assert_eq!(doc_state(g.db(), &original).await, "ABORTED");
    assert_eq!(doc_state(g.db(), &derived).await, "OFFLINE_LOCAL_ACK");
    let aborted_marks = marks_of(g.db(), &original).await;
    let reissue_marks = marks_of(g.db(), &derived).await;
    assert_eq!(
        aborted_marks.len(),
        1,
        "the aborted document keeps its mark"
    );
    assert_eq!(
        reissue_marks
            .iter()
            .map(|m| (m.1.as_str(), m.2.as_str(), m.5))
            .collect::<Vec<_>>(),
        vec![(S1, "SOLD", None)],
        "the re-issue is not admitted over its own aborted original"
    );
    assert!(observations(g.db()).await.is_empty());
    assert_eq!(
        holder_mark(g.db(), FiscalMode::Test, S1).await,
        Some(reissue_marks[0].0),
        "exactly one holding mark: the re-issue's"
    );

    // The link is back: another register selling it is told about the offline receipt.
    g.tax.cut.store(false, Ordering::SeqCst);
    g.sell(B, &[S1]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0]["stamps"][0]["earlier_state"], "OFFLINE_LOCAL_ACK");
    assert_eq!(obs[0]["stamps"][0]["earlier_offline"], true);
    assert_eq!(obs[0]["stamps"][0]["earlier_mark_id"], reissue_marks[0].0);
    assert_eq!(excise_violations(g.db()).await, vec![]);
}

// ── the ledger never fails a receipt ─────────────────────────────────────────

/// A stamp that cannot be kept (100 characters) beside a good one: the receipt is issued, the
/// good stamp is marked, and one CRITICAL row names what was not.
#[tokio::test]
async fn an_unreadable_stamp_is_recorded_as_critical_and_the_receipt_is_issued() {
    let g = gate().await;
    let long = "A".repeat(100);
    let sale = g.sell(A, &[S1, long.as_str()]).await;
    assert_eq!(
        marks_of(g.db(), &sale)
            .await
            .iter()
            .map(|m| m.1.clone())
            .collect::<Vec<_>>(),
        vec![S1.to_string()]
    );
    let failed = rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await;
    assert_eq!(failed.len(), 1);
    assert_eq!(
        (failed[0].0.as_str(), failed[0].1.as_str()),
        ("CRITICAL", A)
    );
    assert_eq!(failed[0].2["failures"][0]["step"], "read");
    assert_eq!(failed[0].2["lnd"], lnd_of(g.db(), &sale).await);
    assert_eq!(excise_violations(g.db()).await, vec![]);
}

/// The ledger table is gone (a damaged database): the look-up fails — the receipt is issued, and
/// one CRITICAL row says its stamps were not recorded.
#[tokio::test]
async fn a_failing_look_up_never_fails_the_receipt() {
    let g = gate().await;
    sqlx::query("DROP TABLE excise_stamp_marks")
        .execute(g.db())
        .await
        .unwrap();
    let sale = g.sell(A, &[S1]).await;
    let failed = rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await;
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0].0, "CRITICAL");
    assert_eq!(failed[0].2["failures"][0]["step"], "look_up");
    assert_eq!(failed[0].2["lnd"], lnd_of(g.db(), &sale).await);
    // The register goes on selling.
    g.sell(A, &[]).await;
}

/// The second stamp's mark cannot be written: the receipt is issued, NONE of its marks stays (the
/// step is all-or-nothing), one CRITICAL row names the failure — and the next receipt is marked.
#[tokio::test]
async fn a_failing_mark_never_fails_the_receipt_and_leaves_no_half() {
    let g = gate().await;
    sqlx::query(
        "CREATE TRIGGER refuse_second BEFORE INSERT ON excise_stamp_marks \
         WHEN NEW.stamp = 'ABCD000002' BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
    )
    .execute(g.db())
    .await
    .unwrap();
    let sale = g.sell(A, &[S1, S2]).await;
    assert!(
        marks_of(g.db(), &sale).await.is_empty(),
        "no half of the marks"
    );
    let failed = rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await;
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0].2["failures"][0]["step"], "record");
    assert!(
        failed[0].2["failures"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("refused by the test"),
        "{failed:#?}"
    );
    sqlx::query("DROP TRIGGER refuse_second")
        .execute(g.db())
        .await
        .unwrap();
    let next = g.sell(A, &[S3]).await;
    assert_eq!(mark_ids(&marks_of(g.db(), &next).await).len(), 1);
    let missed = doc_hex(g.db(), &sale).await;
    assert_eq!(
        excise_violations(g.db()).await,
        vec![
            Violation::ExciseStampNotMarked {
                document_id_hex: missed.clone(),
                stamp: S1.into()
            },
            Violation::ExciseStampNotMarked {
                document_id_hex: missed,
                stamp: S2.into()
            },
        ],
        "the scan sees the receipt the ledger missed"
    );
}
