//! `prro doctor --live`, checks 3–5: the lines it prints from the facts its collector reads
//! (`doctor::live::collect_live` → `live_fact_lines`). The expected lines below are the format
//! strings `run_live` printed before the collector was shared with the admin page's
//! "Перевірити зв'язок з ДПС" — the doctor's output must not change (one line did since: a short
//! pool says to REQUEST codes, `seed-codes` makes rows no document can take). The collector asks the
//! tax service `statusRro` then `lastChk`, nothing else. A scripted tax service in this
//! process; nothing goes to the network.

use std::sync::Mutex;

use async_trait::async_trait;
use prro::doctor::live::{collect_live, live_fact_lines, run_live};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

const FN: &str = "4000000091";

struct Stub {
    status: Mutex<Option<Result<StatusSnapshot, DpsError>>>,
    last: Mutex<Option<Result<CheckAck, DpsError>>>,
    calls: Mutex<Vec<&'static str>>,
}

impl Stub {
    fn new(status: Result<StatusSnapshot, DpsError>, last: Result<CheckAck, DpsError>) -> Self {
        Self {
            status: Mutex::new(Some(status)),
            last: Mutex::new(Some(last)),
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl DpsChannel for Stub {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("the live checks never submit a document")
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
        self.calls.lock().unwrap().push("last_chk");
        self.last.lock().unwrap().take().expect("one lastChk")
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("ping is not a live check")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.calls.lock().unwrap().push("status_rro");
        self.status.lock().unwrap().take().expect("one statusRro")
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        unreachable!("the collector does not ask infoRro")
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        unreachable!("the live checks never ask for codes")
    }
}

fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
    CheckAck {
        id: id.into(),
        id_sign: vec![],
        data_sign,
    }
}

fn online() -> StatusSnapshot {
    StatusSnapshot {
        open_shift: true,
        online: true,
        last_signer: "S".into(),
    }
}

async fn ledger(with_register: bool, local_tip: Option<&str>) -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .unwrap();
    if with_register {
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode, \
             min_offline_codes, max_offline_codes) VALUES (?, '12345678', 'test', 3, 10)",
        )
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
    }
    if let Some(sfn) = local_tip {
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical, server_fiscal_no) \
             VALUES (?, ?, ?, 1, 'SELL', 'ACK', 'b1', 't1', 'ONLINE', '2026-12-10T10:00:00Z', \
                '{}', ?, ?)",
        )
        .bind(vec![0x31u8; 16])
        .bind(vec![0xCEu8; 16])
        .bind(FN)
        .bind(vec![0u8; 32])
        .bind(sfn)
        .execute(&pool)
        .await
        .unwrap();
    }
    (dir, pool)
}

/// The gateway's own offline-code numbers: 50 and 500.
fn general() -> prro::services::offline_sync::auto_replenish::Settings {
    prro::config::OfflineCfg::default().auto_replenish()
}

async fn lines(stub: &Stub, pool: &SqlitePool) -> (Vec<String>, bool) {
    let facts = collect_live(pool, &general(), stub, &CheckSignBlob(vec![1, 2]), FN).await;
    assert_eq!(*stub.calls.lock().unwrap(), vec!["status_rro", "last_chk"]);
    live_fact_lines(&facts, FN)
}

/// `run_live` — what `prro doctor --live` turns into its exit status (`run_live_from_env`
/// fails the run on `false`): a valid key with the server's facts in order passes, a
/// divergence of the last documents fails it (the verdict of checks 3–5 reaches the caller).
#[tokio::test]
async fn run_live_passes_in_sync_and_fails_on_a_divergence() {
    const VALID_TO: &str = "2099-01-01T00:00:00Z";
    let (_d, pool) = ledger(true, Some("7001")).await;
    let in_sync = Stub::new(Ok(online()), Ok(ack("7001", vec![])));
    assert!(
        run_live(
            &pool,
            &general(),
            &in_sync,
            &CheckSignBlob(vec![1]),
            FN,
            VALID_TO,
            "CN=T"
        )
        .await,
        "in sync, a pool warning only: the run passes"
    );
    let diverged = Stub::new(Ok(online()), Ok(ack("7002", vec![])));
    assert!(
        !run_live(
            &pool,
            &general(),
            &diverged,
            &CheckSignBlob(vec![1]),
            FN,
            VALID_TO,
            "CN=T"
        )
        .await,
        "the last documents differ: the run fails"
    );
    // The server's facts in order but the key expired: the run fails all the same (the key's
    // verdict and the facts' verdict must both pass).
    let in_sync_again = Stub::new(Ok(online()), Ok(ack("7001", vec![])));
    assert!(
        !run_live(
            &pool,
            &general(),
            &in_sync_again,
            &CheckSignBlob(vec![1]),
            FN,
            "2000-01-01T00:00:00Z",
            "CN=T"
        )
        .await,
        "an expired key: the run fails"
    );
}

#[tokio::test]
async fn in_sync_with_a_genesis_tip_and_a_short_pool() {
    let (_d, pool) = ledger(true, Some("7001")).await;
    // Rows no document can take (`offline_sessions::usable_codes`): the pool is short with them.
    prro::admin::seed_offline_codes(&pool, FN, 1, 5, "drill")
        .await
        .unwrap();
    let stub = Stub::new(Ok(online()), Ok(ack("7001", vec![])));
    let (got, ok) = lines(&stub, &pool).await;
    assert_eq!(
        got,
        vec![
            "[OK]   status: open_shift=true online=true last_signer=S",
            "[OK]   last_chk: id=7001 data_sign empty — FN genesis (next <MAC> is empty)",
            "[OK]   ledger:  IN_SYNC — sfn=7001",
            "[WARN] pool:    0 available < min=3 — request more codes \
             (`prro admin request-offline-codes`)",
        ]
    );
    assert!(ok);
}

/// A register that has no minimum of its own is judged by the gateway's: an empty pool is short,
/// not "0 available (min=0)".
#[tokio::test]
async fn the_pool_is_compared_with_the_minimum_in_force() {
    let (_d, pool) = ledger(true, Some("7001")).await;
    sqlx::query("UPDATE fiscal_number_config SET min_offline_codes = 0, max_offline_codes = 0")
        .execute(&pool)
        .await
        .unwrap();
    let stub = Stub::new(Ok(online()), Ok(ack("7001", vec![])));
    let (got, ok) = lines(&stub, &pool).await;
    assert_eq!(
        got[3],
        "[WARN] pool:    0 available < min=50 — request more codes \
         (`prro admin request-offline-codes`)"
    );
    assert!(ok, "a warning only");
}

#[tokio::test]
async fn diverged_tips_fail() {
    let (_d, pool) = ledger(true, Some("7001")).await;
    let stub = Stub::new(Ok(online()), Ok(ack("7002", vec![])));
    let (got, ok) = lines(&stub, &pool).await;
    assert_eq!(
        got[2],
        "[FAIL] ledger:  DIVERGED — local_tip=7001 server_tip=7002"
    );
    assert!(!ok);
}

#[tokio::test]
async fn an_empty_server_and_an_unknown_register() {
    let (_d, pool) = ledger(false, None).await;
    let stub = Stub::new(
        Err(DpsError::Transport("down".into())),
        Err(DpsError::NotFound),
    );
    let (got, ok) = lines(&stub, &pool).await;
    assert_eq!(
        got,
        vec![
            "[FAIL] status: status_rro failed — DPS transport: down".to_string(),
            "[OK]   last_chk: NotFound — FN has no submitted docs on server (informational)"
                .to_string(),
            "[OK]   ledger:  NO_LOCAL_STATE (no server tip; no local tip)".to_string(),
            format!("[SKIP] pool:    FN={FN} not in local fiscal_number_config (NO_CONFIG)"),
        ]
    );
    assert!(!ok);
}

#[tokio::test]
async fn a_failed_tip_read_with_local_documents_and_a_bad_signature() {
    let (_d, pool) = ledger(true, Some("7001")).await;
    let stub = Stub::new(Ok(online()), Err(DpsError::Transport("lost".into())));
    let (got, ok) = lines(&stub, &pool).await;
    assert_eq!(got[1], "[FAIL] last_chk: DPS transport: lost");
    assert_eq!(
        got[2],
        "[WARN] ledger:  local has submitted docs but server returned NotFound"
    );
    assert!(!ok);

    let (_d2, pool2) = ledger(false, None).await;
    let stub = Stub::new(Ok(online()), Ok(ack("7003", vec![1, 2, 3])));
    let (got, ok) = lines(&stub, &pool2).await;
    assert!(
        got[1].starts_with("[FAIL] last_chk: id=7003 data_sign_len=3 CMS eContent strip failed: "),
        "{got:?}"
    );
    assert_eq!(
        got[2],
        "[OK]   ledger:  NO_LOCAL_STATE — server tip exists but local DB has no submitted docs \
         (new or empty ledger)"
    );
    assert!(!ok);
}
