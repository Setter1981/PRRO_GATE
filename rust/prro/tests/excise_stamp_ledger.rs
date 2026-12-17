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
//! A reject before `SENT` is driven for real (the stub refuses the send with `-2`). Where a
//! document's later fate is costlier to drive (a rest in `ERROR_RETRYABLE`, an abort, the
//! `NotAcceptedOffline` rollback, a return that never got issued), the test issues the receipt for
//! real and then puts its row in the state that fate leaves — the ledger itself is never touched:
//! that is the point (whether a mark counts follows its document's state).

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
    /// Answers given before accepting again (a refusal of the next send, …).
    script: Mutex<std::collections::VecDeque<Result<CheckAck, DpsError>>>,
}

impl Tax {
    fn accept(&self) -> Result<CheckAck, DpsError> {
        if let Some(answer) = self.script.lock().unwrap().pop_front() {
            return answer;
        }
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
        script: Mutex::new(std::collections::VecDeque::new()),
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
        let out = r.unwrap_or_else(|e| {
            panic!("assertion failed: {op} {stamps:?} on {fiscal_number} is not issued: {e:?}")
        });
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

    /// Put the document of `request_id` in `state` — the row a later fate (a parked retry, an
    /// abort, the rollback) leaves; the ledger is not touched. The server's fiscal number stays:
    /// whether a SALE holds depends on its state alone (and the register's chain projection stays
    /// as it was, so the register goes on issuing).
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

    /// Put an ONLINE document of `request_id` in a state it rests in before it was ever issued
    /// (`SENDING`, `ERROR_RETRYABLE`, `REJECTED`, …): the state AND no server fiscal number, as
    /// such a document has. The register is not used for documents afterwards (its chain
    /// projection no longer counts this one).
    async fn leave_unissued(&self, request_id: &[u8; 16], state: &str) {
        let n = sqlx::query(
            "UPDATE fiscal_documents SET state = ?, server_fiscal_no = NULL \
             WHERE request_id = ? AND offline_fiscal_no IS NULL",
        )
        .bind(state)
        .bind(&request_id[..])
        .execute(self.db())
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(n, 1);
    }

    /// Serve a sale of `stamps` on `fiscal_number` that is NOT expected to be issued.
    async fn sell_refused(
        &self,
        fiscal_number: &str,
        stamps: &[&str],
    ) -> ([u8; 16], Result<FiscalOutcome, FiscalError>) {
        let n = self.idem.fetch_add(1, Ordering::SeqCst);
        let (row, r) = self
            .serve(entry(
                fiscal_number,
                "SELL",
                &receipt(stamps),
                &format!("SELL-{n}"),
                Some(TOTAL),
            ))
            .await;
        (row.request_id, r)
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
            "earlier_holders": 1,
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

    // Another register of the same mode sells it: observed, naming register A's latest receipt —
    // and both of A's receipts hold it (S1 let the resale through).
    let third = g.sell(B, &[S1]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 2);
    assert_eq!(obs[1]["fn"], B);
    assert_eq!(obs[1]["stamps"][0]["earlier_holders"], 2);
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
        assert_eq!(
            holds(state, false, false),
            online,
            "{state:?}, online origin"
        );
        assert_eq!(
            holds(state, true, false),
            offline,
            "{state:?}, offline origin"
        );
        // The operator's "not accepted" ruling frees a document in manual reconciliation, and
        // changes nothing for any other state (only that ruling marks a document).
        let ruled = state != RequiresManualReconciliation;
        assert_eq!(
            holds(state, true, true),
            offline && ruled,
            "{state:?}, offline origin, ruled not accepted"
        );
        assert_eq!(
            holds(state, false, true),
            online && ruled,
            "{state:?}, online origin, ruled not accepted"
        );
    }
}

/// Which marks COUNT in the read rule, over every state and lane: a sale's while it holds (in
/// flight included), a return's only once the return is issued — online, once the server's
/// number is stamped; offline, once it was issued locally (`OFFLINE_LOCAL_ACK` and on).
#[test]
fn which_marks_count() {
    use excise_stamp_marks::{document_mark_counts, DocumentMarkKind::*};
    use DocState::*;
    // (state, sale counts online, sale counts offline, return counts offline)
    for (state, sold_online, sold_offline, returned_offline) in [
        (Prepared, true, true, false),
        (Signed, true, true, false),
        (Encrypted, true, true, false),
        (Sending, true, true, true),
        (Sent, true, true, true),
        (Kvt1, true, true, true),
        (Kvt2, true, true, true),
        (Ack, true, true, true),
        (OfflineLocalAck, true, true, true),
        (ErrorRetryable, true, true, true),
        (RequiresManualReconciliation, true, true, true),
        (Rejected, false, true, true),
        (Aborted, false, false, false),
        (Cancelled, false, false, false),
    ] {
        for sfn in [None, Some("SFN-1")] {
            assert_eq!(
                document_mark_counts(Sold, state, None, sfn, false),
                sold_online,
                "SOLD, {state:?}, online, server number {sfn:?}"
            );
            // An online return counts once — and only once — the server's number is stamped.
            assert_eq!(
                document_mark_counts(Returned, state, None, sfn, false),
                sfn.is_some(),
                "RETURNED, {state:?}, online, server number {sfn:?}"
            );
        }
        assert_eq!(
            document_mark_counts(Sold, state, Some(7), None, false),
            sold_offline,
            "SOLD, {state:?}, offline"
        );
        assert_eq!(
            document_mark_counts(Returned, state, Some(7), None, false),
            returned_offline,
            "RETURNED, {state:?}, offline"
        );
    }
    // A document ruled NOT ACCEPTED (it rests in manual reconciliation) counts for nothing.
    for kind in [Sold, Returned] {
        assert!(document_mark_counts(
            kind,
            RequiresManualReconciliation,
            Some(7),
            None,
            false
        ));
        assert!(!document_mark_counts(
            kind,
            RequiresManualReconciliation,
            Some(7),
            None,
            true
        ));
    }
}

/// A sale that was never a receipt does not hold its stamps; one that may still become one does.
/// The pre-SENT reject is driven for real: the tax service refuses the send (`-2`) and the
/// document goes `SENDING → REJECTED` without a server number.
#[tokio::test]
async fn a_sale_never_issued_does_not_hold_and_one_that_may_still_be_does() {
    let g = gate().await;
    // Aborted: never a receipt.
    let aborted = g.sell(A, &[S2]).await;
    g.leave_in(&aborted, "ABORTED").await;
    // Parked for a retry: it may still be issued — it holds.
    let parked = g.sell(A, &[S3]).await;
    g.leave_in(&parked, "ERROR_RETRYABLE").await;
    // Rejected before SENT (online), for real: never a receipt.
    g.tax
        .script
        .lock()
        .unwrap()
        .push_back(Err(DpsError::Server {
            code: -2,
            message: "ERROR_CHECK".into(),
        }));
    let (rejected, answer) = g.sell_refused(A, &[S1]).await;
    assert!(
        matches!(answer, Err(FiscalError::DpsRejected { .. })),
        "{answer:?}"
    );
    assert_eq!(doc_state(g.db(), &rejected).await, "REJECTED");
    let sfn: Option<String> =
        sqlx::query_scalar("SELECT server_fiscal_no FROM fiscal_documents WHERE request_id = ?")
            .bind(&rejected[..])
            .fetch_one(g.db())
            .await
            .unwrap();
    assert_eq!(sfn, None, "rejected before SENT");
    assert_eq!(marks_of(g.db(), &rejected).await.len(), 1, "its mark stays");

    g.sell(B, &[S1, S2]).await;
    assert!(observations(g.db()).await.is_empty(), "nothing holds them");
    g.sell(B, &[S3]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0]["stamps"][0]["earlier_state"], "ERROR_RETRYABLE");
    assert_eq!(obs[0]["stamps"][0]["earlier_fiscal_number"], A);
    assert_eq!(excise_violations(g.db()).await, vec![]);
}

/// A return gives its stamp back only once it is ISSUED: a return still on its way, or one that
/// ends rejected before it was ever issued, gives nothing back.
#[tokio::test]
async fn a_return_not_issued_gives_nothing_back() {
    let g = gate().await;
    let sale = g.sell(A, &[S1]).await;
    let sale_mark = marks_of(g.db(), &sale).await[0].0;
    let back = g.take_back(A, &[S1]).await;
    assert_eq!(
        holder_mark(g.db(), FiscalMode::Test, S1).await,
        None,
        "issued: free"
    );
    for state in ["SENDING", "ERROR_RETRYABLE", "REJECTED"] {
        g.leave_unissued(&back, state).await;
        let by = holder(g.db(), FiscalMode::Test, S1)
            .await
            .unwrap_or_else(|| panic!("a return resting in {state} frees nothing"));
        assert_eq!((by.mark_id, by.holders), (sale_mark, 1), "{state}");
    }
    g.sell(B, &[S1]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0]["stamps"][0]["earlier_mark_id"], sale_mark);
}

/// Several holders (S1 lets a resale through): sale A, sale B, one return — one holder is left.
#[tokio::test]
async fn two_sales_and_one_return_leave_the_stamp_held() {
    let g = gate().await;
    g.sell(A, &[S1]).await;
    let resale = g.sell(B, &[S1]).await;
    let resale_mark = marks_of(g.db(), &resale).await[0].0;
    g.take_back(A, &[S1]).await;
    let by = holder(g.db(), FiscalMode::Test, S1).await.expect("held");
    assert_eq!((by.mark_id, by.holders), (resale_mark, 1));
    g.sell(A, &[S1]).await;
    let obs = observations(g.db()).await;
    assert_eq!(
        obs.len(),
        2,
        "B's resale and A's sale after the return: {obs:#?}"
    );
    assert_eq!(obs[1]["stamps"][0]["earlier_mark_id"], resale_mark);
    assert_eq!(obs[1]["stamps"][0]["earlier_holders"], 1);
    prro::db::invariant_scan::assert_clean(g.db()).await;
}

/// A return of a bottle no receipt of the ledger sold (sold before the ledger existed) releases
/// nothing — it cannot pay in advance for a later sale.
#[tokio::test]
async fn a_return_before_any_sale_releases_nothing() {
    let g = gate().await;
    g.sell(A, &[]).await; // cash in the drawer for the return
    g.take_back(A, &[S2]).await;
    let first = g.sell(B, &[S2]).await;
    assert!(
        observations(g.db()).await.is_empty(),
        "the first sale is not a resale"
    );
    g.sell(A, &[S2]).await;
    let obs = observations(g.db()).await;
    assert_eq!(obs.len(), 1, "the second sale is: {obs:#?}");
    assert_eq!(
        obs[0]["stamps"][0]["earlier_mark_id"],
        marks_of(g.db(), &first).await[0].0
    );
    prro::db::invariant_scan::assert_clean(g.db()).await;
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
    // The held document rests in manual reconciliation, NOT yet ruled on (no `chain_superseded_at`:
    // the tax service may have it — it holds); its later successors are cancelled (re-rung to
    // make them lawful — operator decision 2026-12-16). The ruling itself is
    // `a_document_ruled_not_accepted_frees_its_stamps`. The ledger is not touched.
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

/// Operator decision 2026-12-16: a receipt in manual reconciliation holds its stamps (the tax
/// service may have it) until the operator rules it NOT ACCEPTED; then they are free, so the
/// receipt rung again is not taken for a resale of its own predecessor. The offline ruling
/// (`NotAcceptedOffline`) leaves the document in `REQUIRES_MANUAL_RECONCILIATION` with
/// `chain_superseded_at` set — the two writes `delivery_reservation::complete_operator_pending`
/// makes to the held document, put here directly; its later successors are `CANCELLED`.
#[tokio::test]
async fn a_document_ruled_not_accepted_frees_its_stamps() {
    let g = gate().await;
    g.go_offline(A).await;
    let held = g.sell(A, &[S1]).await;
    let successor = g.sell(A, &[S2]).await;
    g.leave_in(&held, "REQUIRES_MANUAL_RECONCILIATION").await;
    let by = holder(g.db(), FiscalMode::Test, S1)
        .await
        .expect("awaiting the ruling: held");
    assert_eq!(by.state, Some(DocState::RequiresManualReconciliation));

    // The ruling: not accepted.
    sqlx::query(
        "UPDATE fiscal_documents SET chain_superseded_at = datetime('now') WHERE request_id = ?",
    )
    .bind(&held[..])
    .execute(g.db())
    .await
    .unwrap();
    g.leave_in(&successor, "CANCELLED").await;
    assert_eq!(
        holder(g.db(), FiscalMode::Test, S1).await,
        None,
        "ruled: free"
    );

    // The receipts are rung again (here on another register): not a resale.
    g.sell(B, &[S1, S2]).await;
    assert!(observations(g.db()).await.is_empty());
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

/// The ledger table is gone (a damaged database): the look-up fails and so does the record step —
/// the receipt is issued, and one CRITICAL row names both failures.
///
/// What this proves: a failed read and a failed write of the ledger are caught, recorded and not
/// turned into a failed receipt. What it does NOT prove: the savepoint — a statement that fails to
/// prepare ("no such table") changes nothing and does not end the transaction, so this would pass
/// without any savepoint. The savepoint's teeth are
/// `a_failing_mark_never_fails_the_receipt_and_leaves_no_half` (a write undone half-way) and
/// `a_transaction_the_ledger_cannot_survive_commits_nothing_of_the_receipt`.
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
    assert_eq!(failed[0].2["failures"][1]["step"], "record");
    assert_eq!(failed[0].2["lnd"], lnd_of(g.db(), &sale).await);
    // The register goes on selling. A receipt without stamps does not go to the ledger at all:
    // with the table gone it still adds no failure row (one that looked the ledger up for
    // nothing would fail on the missing table and write a second CRITICAL row).
    g.sell(A, &[]).await;
    let failed = rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await;
    assert_eq!(failed.len(), 1, "{failed:#?}");
}

/// The look-up fails (a stamp's history names a document that is not there — a damaged ledger,
/// made here with the foreign keys off on one connection) but the record step still runs: the
/// sale's marks are written (without `admitted_over`), and the CRITICAL row says the look-up
/// failed.
#[tokio::test]
async fn a_failed_look_up_still_writes_the_marks() {
    let g = gate().await;
    let mut conn = g.db().acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO excise_stamp_marks (scope, stamp, kind, document_id, fiscal_number) \
         VALUES ('test', ?, 'SOLD', ?, ?)",
    )
    .bind(S1)
    .bind(vec![0xEEu8; 16])
    .bind(B)
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let sale = g.sell(A, &[S1, S2]).await;
    assert_eq!(
        marks_of(g.db(), &sale)
            .await
            .iter()
            .map(|m| (m.1.as_str(), m.2.as_str(), m.5))
            .collect::<Vec<_>>(),
        vec![(S1, "SOLD", None), (S2, "SOLD", None)],
        "the marks are written, admitted over nothing"
    );
    let failed = rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await;
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0].2["failures"][0]["step"], "look_up");
    assert_eq!(failed[0].2["failures"].as_array().unwrap().len(), 1);
    assert!(observations(g.db()).await.is_empty());
}

/// A mark skipped without an error (here a test trigger's `RAISE(IGNORE)`; in production an
/// `INSERT OR IGNORE` that met a constraint) is found by counting the document's marks: a
/// CRITICAL row says how many are missing; the receipt is issued.
#[tokio::test]
async fn a_mark_skipped_silently_is_a_ledger_failure() {
    let g = gate().await;
    sqlx::query(
        "CREATE TRIGGER skip_second BEFORE INSERT ON excise_stamp_marks \
         WHEN NEW.stamp = 'ABCD000002' BEGIN SELECT RAISE(IGNORE); END",
    )
    .execute(g.db())
    .await
    .unwrap();
    let sale = g.sell(A, &[S1, S2]).await;
    assert_eq!(marks_of(g.db(), &sale).await.len(), 1);
    let failed = rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await;
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0].2["failures"][0]["step"], "record");
    assert_eq!(
        failed[0].2["failures"][0]["detail"],
        "1 of 2 marks were not written"
    );
}

/// A stamp holding a control character (a NUL included) is not kept (the table's CHECK would
/// refuse it): it goes the "unreadable" way, the good stamp beside it is marked, and the invariant
/// scan — reading the stored payload in SQL by the same rule — agrees.
///
/// Such a receipt is then refused at signing (`SIGN_INTERNAL`) — not by the ledger: the signing
/// stage cannot carry a control character in a stamp, and the ingress refuses such a stamp before
/// anything is minted. The ledger's part — the mint with its marks — is what is asserted here.
#[tokio::test]
async fn a_stamp_with_a_control_character_is_unreadable_and_the_scan_agrees() {
    let g = gate().await;
    let (sale, _refused_at_signing) = g
        .sell_refused(A, &[S1, "AB\u{0}CD", "AB\tCD", "AB\u{7f}CD", "AB\u{85}CD"])
        .await;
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
    assert_eq!(failed[0].2["failures"].as_array().unwrap().len(), 4);
    assert_eq!(excise_violations(g.db()).await, vec![]);
}

/// What a CRITICAL row quotes is capped: at most 10 failures (then "and N more"), each failure's
/// text and each quoted value cut, at most 10 stamps listed (with their count).
#[tokio::test]
async fn a_ledger_failure_row_quotes_a_capped_amount() {
    let g = gate().await;
    let good: Vec<String> = (1..=12).map(|i| format!("GOOD{i:06}")).collect();
    let bad: Vec<String> = (0..13).map(|i| format!("{i}{}", "X".repeat(300))).collect();
    let all: Vec<&str> = good.iter().chain(bad.iter()).map(String::as_str).collect();
    g.sell(A, &all).await;
    let failed = rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await;
    assert_eq!(failed.len(), 1);
    let row = &failed[0].2;
    let failures = row["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 11, "{row:#}");
    assert_eq!(failures[10]["step"], "more");
    assert_eq!(failures[10]["detail"], "and 3 more");
    for f in &failures[..10] {
        let detail = f["detail"].as_str().unwrap();
        assert!(detail.chars().count() <= 161, "{detail}");
        assert!(detail.contains('…'), "{detail}");
    }
    assert_eq!(row["stamp_count"], 12);
    assert_eq!(row["stamps"].as_array().unwrap().len(), 10);
}

/// The two audit rows are written under the savepoint too: when the observation row cannot be
/// written, the receipt is issued, its marks are there, and the CRITICAL row says so; when
/// neither row can be written, the receipt is still issued (a log line is the last record).
#[tokio::test]
async fn failing_ledger_audit_rows_never_fail_the_receipt() {
    let g = gate().await;
    sqlx::query(
        "CREATE TRIGGER refuse_observation BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = 'EXCISE_STAMP_RESALE_OBSERVED' \
         BEGIN SELECT RAISE(ABORT, 'no observation row'); END",
    )
    .execute(g.db())
    .await
    .unwrap();
    let first = g.sell(A, &[S1]).await;
    let resale = g.sell(B, &[S1]).await;
    assert!(observations(g.db()).await.is_empty());
    assert_eq!(
        marks_of(g.db(), &resale).await[0].5,
        Some(marks_of(g.db(), &first).await[0].0),
        "the marks are written all the same"
    );
    let failed = rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await;
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0].2["failures"][0]["step"], "observe");

    sqlx::query(
        "CREATE TRIGGER refuse_failure_row BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = 'EXCISE_STAMP_LEDGER_FAILED' \
         BEGIN SELECT RAISE(ABORT, 'no failure row'); END",
    )
    .execute(g.db())
    .await
    .unwrap();
    let again = g.sell(A, &[S1]).await;
    assert_eq!(marks_of(g.db(), &again).await.len(), 1);
    assert_eq!(rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await.len(), 1);
    assert!(observations(g.db()).await.is_empty());
}

/// When the ledger's failure takes the whole SQLite transaction with it (a test trigger's
/// `RAISE(ROLLBACK)` — the same effect as a full disk or an I/O error), `ROLLBACK TO` finds no
/// savepoint and the acquire step fails: NOTHING of the receipt is committed — no document, no
/// local number, no lease (the inbox row is still NEW), no audit row. The write path then refuses
/// the request (`ACQUIRE_INTERNAL`) and closes the inbox row, as for any failed acquire.
#[tokio::test]
async fn a_transaction_the_ledger_cannot_survive_commits_nothing_of_the_receipt() {
    use prro::runtime::ingress::canonical_builder::build_canonical;
    use prro::services::write_path::stage_acquire;

    let g = gate().await;
    sqlx::query(
        "CREATE TRIGGER end_the_transaction BEFORE INSERT ON excise_stamp_marks \
         BEGIN SELECT RAISE(ROLLBACK, 'the test ends the transaction'); END",
    )
    .execute(g.db())
    .await
    .unwrap();
    let next_lnd = |pool: SqlitePool| async move {
        sqlx::query_scalar::<_, i64>("SELECT next_lnd FROM node_state WHERE fiscal_number = ?")
            .bind(A)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let lnd_before = next_lnd(g.db().clone()).await;
    let audit_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(g.db())
        .await
        .unwrap();
    let row = match inbox::insert(
        g.db(),
        &entry(A, "SELL", &receipt(&[S1]), "dead-tx", Some(TOTAL)),
    )
    .await
    .unwrap()
    {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("{other:?}"),
    };
    let command = build_canonical(&row).expect("the command");
    let acquired =
        stage_acquire::run(g.db(), g.app.db_secure(), DRIVER, row.request_id, command).await;
    assert!(acquired.is_err(), "the acquire step fails: {acquired:?}");
    let docs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE request_id = ?")
            .bind(&row.request_id[..])
            .fetch_one(g.db())
            .await
            .unwrap();
    assert_eq!(docs, 0, "no document");
    assert_eq!(
        next_lnd(g.db().clone()).await,
        lnd_before,
        "no local number"
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE request_id = ?")
            .bind(&row.request_id[..])
            .fetch_one(g.db())
            .await
            .unwrap();
    assert_eq!(status, "NEW", "no lease");
    let audit_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(g.db())
        .await
        .unwrap();
    assert_eq!(audit_after, audit_before, "no audit row");
    assert_eq!(all_marks(g.db()).await, 0);

    // Through the write path: the request is refused and its inbox row closed.
    let answer = g.wp.fiscalize(&row).await;
    assert!(
        matches!(answer, Err(FiscalError::Internal { .. })),
        "{answer:?}"
    );
    sqlx::query("DROP TRIGGER end_the_transaction")
        .execute(g.db())
        .await
        .unwrap();
    // The register sells on.
    g.sell(A, &[S1]).await;
}

/// A request whose document was minted (PREPARED, marks and an observation written) and then
/// picked up again (the lease re-taken — a worker restarted before signing) is RESUMED: its marks
/// stay as they were and no second observation row is written; the receipt completes.
#[tokio::test]
async fn a_resumed_lease_neither_marks_nor_observes_again() {
    use prro::runtime::ingress::canonical_builder::build_canonical;
    use prro::services::write_path::stage_acquire;
    use prro::services::write_path::types::WorkerProcessResult;

    let g = gate().await;
    g.sell(A, &[S1]).await;
    let row = match inbox::insert(
        g.db(),
        &entry(B, "SELL", &receipt(&[S1, S2]), "resumed", Some(TOTAL)),
    )
    .await
    .unwrap()
    {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("{other:?}"),
    };
    let first = stage_acquire::run(
        g.db(),
        g.app.db_secure(),
        DRIVER,
        row.request_id,
        build_canonical(&row).unwrap(),
    )
    .await
    .unwrap();
    assert!(
        matches!(first, WorkerProcessResult::Proceed(_)),
        "{first:?}"
    );
    let marks = marks_of(g.db(), &row.request_id).await;
    assert_eq!(marks.len(), 2);
    assert_eq!(observations(g.db()).await.len(), 1);

    // The lease is given back (what a restarted worker finds) and the request served again.
    sqlx::query("UPDATE ingress_inbox SET status = 'NEW' WHERE request_id = ?")
        .bind(&row.request_id[..])
        .execute(g.db())
        .await
        .unwrap();
    let again = stage_acquire::run(
        g.db(),
        g.app.db_secure(),
        DRIVER,
        row.request_id,
        build_canonical(&row).unwrap(),
    )
    .await
    .unwrap();
    assert!(
        matches!(again, WorkerProcessResult::Resumed(_)),
        "{again:?}"
    );
    assert_eq!(
        marks_of(g.db(), &row.request_id).await,
        marks,
        "marks unchanged"
    );
    assert_eq!(observations(g.db()).await.len(), 1, "no second observation");

    // And through the write path to the end.
    sqlx::query("UPDATE ingress_inbox SET status = 'NEW' WHERE request_id = ?")
        .bind(&row.request_id[..])
        .execute(g.db())
        .await
        .unwrap();
    let done =
        g.wp.fiscalize(&row)
            .await
            .expect("the resumed receipt is issued");
    assert_eq!(done.document_state, DocState::Ack);
    assert_eq!(marks_of(g.db(), &row.request_id).await, marks);
    assert_eq!(observations(g.db()).await.len(), 1);
    assert!(rows_of(g.db(), EXCISE_STAMP_LEDGER_FAILED).await.is_empty());
}

/// The look-up's query plan: a search of `ix_esm_scope_stamp` on `(scope, stamp)` — already in
/// `mark_id` order, no sort — and a primary-key search of each mark's document. Never a scan.
#[tokio::test]
async fn the_look_up_searches_one_stamps_marks_by_index() {
    use sqlx::Row;
    let g = gate().await;
    let plan: Vec<String> = sqlx::query(&format!(
        "EXPLAIN QUERY PLAN {}",
        excise_stamp_marks::STAMP_HISTORY_SQL
    ))
    .fetch_all(g.db())
    .await
    .unwrap()
    .iter()
    .map(|r| r.get::<String, _>("detail"))
    .collect();
    assert_eq!(plan.len(), 2, "{plan:#?}");
    assert_eq!(
        plan[0], "SEARCH m USING INDEX ix_esm_scope_stamp (scope=? AND stamp=?)",
        "{plan:#?}"
    );
    assert!(
        plan[1].starts_with("SEARCH d USING ") && plan[1].contains("(document_id=?)"),
        "{plan:#?}"
    );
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
