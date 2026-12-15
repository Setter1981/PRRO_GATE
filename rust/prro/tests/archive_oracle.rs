//! Archive slice S1 — the ORACLE: the gateway's own issued documents of a real test run go
//! through the archive's one entrance and come out exactly as the ledger issued them.
//!
//! The run drives the live write path (the production binding, the live offline door, the
//! live drain) with the suite's deterministic attached-CMS test signer, so every document's
//! signed bytes carry its XML: an online shift open and sale, an offline session (BEGIN, a
//! sale, a return, END) drained, a Z. Then the test-support exporter — the production mapping
//! `archive::own_history` (ledger document → exchange record), no production command — writes
//! the exchange file, and `archive::import` takes it. Asserted:
//! * the archive holds exactly the issued documents — hashes, kinds, fiscal numbers, Z
//!   number, the signed bytes, the XML and the tax service's answers byte for byte — as one
//!   unbroken chain from the register's genesis, anchored to this gateway's own ledger;
//! * every table of the main database but the audit log is byte-identical before and after;
//! * `invariant_scan` is clean after.

mod archive_common;
mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use archive_common::attached_crypto::attached_signing_ctx;
use common::{ack, StubDpsChannel};
use prro::app::App;
use prro::archive::import::{import, Anchor, ImportOptions, Outcome};
use prro::archive::own_history::{
    kind_of, ledger_documents, own_history_header, record_from_ledger, Mapped,
};
use prro::archive::store::{self, ReadOpen};
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::ingress_inbox::{
    self as inbox, InboxInsertOutcome, InboxRow, NewInboxEntry,
};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalOutcome, WritePathEntry};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{CheckAck, CheckSignBlob};
use prro::ScheduledDrainOutcome;
use prro_archive_contract::{Record, Writer};

const FN: &str = "8000000003";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Invented item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

fn cfg_toml(db_path: &str) -> String {
    format!(
        r#"
app_name = "prro"
version  = "0.1.0"

[database]
db_path = "{db_path}"
secure_db_path = "{db_path}_secure"

[admin_ui]
enabled = false
listen  = "127.0.0.1:8445"
"#
    )
}

/// The deterministic attached-CMS test signer for every operator.
struct AttachedLoader;

#[async_trait]
impl OperatorKeyLoader for AttachedLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = attached_signing_ctx();
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

fn kvt1(sfn: &str) -> CheckAck {
    CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

fn entry(op: &str, payload: &str, idem: &str, total: Option<i64>) -> NewInboxEntry {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(payload.as_bytes()).into();
    NewInboxEntry {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key: idem.into(),
        payload_json: payload.into(),
        payload_sha256_canonical,
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some(DRIVER.into()),
        business_ts: Some("2026-07-07T12:00:00Z".into()),
        total_sum_kop: total,
    }
}

async fn drive(wp: &dyn WritePathEntry, pool: &SqlitePool, entry: NewInboxEntry) -> FiscalOutcome {
    let row: InboxRow = match inbox::insert(pool, &entry).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    };
    wp.fiscalize(&row).await.expect("the document is issued")
}

/// Every table of the main database but the audit log (and its sequence), row by row.
async fn tables(pool: &SqlitePool) -> BTreeMap<String, Vec<String>> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' \
         AND name NOT IN ('audit_log', 'sqlite_sequence') ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut out = BTreeMap::new();
    for table in names {
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
                .bind(&table)
                .fetch_all(pool)
                .await
                .unwrap();
        let expr = columns
            .iter()
            .map(|c| format!("quote(\"{c}\")"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let mut rows: Vec<String> = sqlx::query_scalar(&format!("SELECT {expr} FROM \"{table}\""))
            .fetch_all(pool)
            .await
            .unwrap();
        rows.sort();
        out.insert(table, rows);
    }
    out
}

/// A test run of the register: online open and sale, an offline session drained, a Z.
async fn issue_a_day(app: &App) {
    let fn_config = fn_cfg::NewFnConfig {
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
    };
    fn_cfg::insert(app.db(), &fn_config).await.unwrap();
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
    let sfns = ["DPS-OR-OPEN", "DPS-OR-SELL", "DPS-OR-Z"];
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(sfns.iter().map(|s| Ok(ack(s))).collect())
            .with_last_chk_queue(sfns.iter().map(|s| Ok(kvt1(s))).collect()),
    );
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &AttachedLoader)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .unwrap();
    let wp = production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(prro::services::time_budget::FixedClock::from_rfc3339(
            "2026-07-07T12:30:00Z",
        )),
    );

    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "or-open", None),
    )
    .await;
    assert_eq!(open.document_state, DocState::Ack);
    let sell = drive(
        &*wp,
        app.db(),
        entry("SELL", SELL_PAYLOAD, "or-sell", Some(TOTAL_KOP)),
    )
    .await;
    assert_eq!(sell.document_state, DocState::Ack);

    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .unwrap();
    let codes: Vec<String> = (0..6).map(|i| format!("OR-OFF-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .unwrap();
    for (op, idem) in [("SELL", "or-off-sell"), ("RETURN", "or-off-return")] {
        let out = drive(
            &*wp,
            app.db(),
            entry(op, SELL_PAYLOAD, idem, Some(TOTAL_KOP)),
        )
        .await;
        assert_eq!(out.document_state, DocState::OfflineLocalAck);
    }
    prro::admin::go_online(app.db(), FN, "dps restored")
        .await
        .unwrap();
    let sends: Vec<_> = (0..4)
        .map(|i| Ok(ack(&format!("DPS-OR-DRAIN-{i}"))))
        .collect();
    let lasts: Vec<_> = (0..4)
        .map(|i| {
            Ok(CheckAck {
                id: format!("DPS-OR-DRAIN-{i}"),
                id_sign: vec![],
                data_sign: vec![(i as u8).wrapping_add(0xA0); 64],
            })
        })
        .collect();
    let drain_dps = StubDpsChannel::with_queue(sends).with_last_chk_queue(lasts);
    let signing_ctx = attached_signing_ctx();
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let view = RuntimeView {
        dps: &drain_dps,
        signing_ctx: &signing_ctx,
        fn_sign: &fn_sign,
    };
    match app
        .drain_offline_backlog_scheduled(FN, &view)
        .await
        .unwrap()
    {
        ScheduledDrainOutcome::Ran(s) => assert!(s.finalized(), "the offline session is drained"),
        ScheduledDrainOutcome::SkippedBackoff { .. } => panic!("the drain must run"),
    }
    let z = drive(&*wp, app.db(), entry("Z_REPORT", "{}", "or-z", None)).await;
    assert_eq!(z.document_state, DocState::Ack);
}

/// The exchange file of `records`, through the format's own writer.
fn export_file(dir: &Path, records: &[Record]) -> std::path::PathBuf {
    let header = own_history_header(FN, records, "2026-12-15T10:00:00Z");
    let mut writer = Writer::new(Vec::new(), header).unwrap();
    for record in records {
        writer.record(record).unwrap();
    }
    let file = dir.join("own.prro-archive.gz");
    std::fs::write(&file, writer.finish().unwrap()).unwrap();
    file
}

/// The register's ledger, booted and issued, and its documents as exchange records.
async fn own_history(dir: &Path) -> (App, Vec<Record>) {
    let db_path = dir.join("oracle.db");
    let cfg =
        AppConfig::from_toml(&cfg_toml(&db_path.display().to_string().replace('\\', "/"))).unwrap();
    let app = App::boot(cfg).await.unwrap();
    issue_a_day(&app).await;
    let records = ledger_documents(app.db(), FN)
        .await
        .unwrap()
        .iter()
        .map(|doc| match record_from_ledger(doc) {
            Mapped::Record(record) => *record,
            other => panic!("lnd {}: {other:?}", doc.lnd),
        })
        .collect();
    (app, records)
}

/// The "ledger" anchor cannot carry a foreign file: when the file's newest document is one this
/// gateway issued, EVERY issued document of the file must be one of its ledger, with the same
/// content hash — here the first one is another program's shift open, and the file is refused.
#[tokio::test]
async fn a_file_ending_in_our_document_but_carrying_a_foreign_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (app, mut records) = own_history(dir.path()).await;
    let mut foreign = archive_common::ChainBuilder::new(FN, None);
    foreign.shift_open("2026-07-07T09:00:00");
    records[0] = foreign.records.remove(0);
    let file = export_file(dir.path(), &records);

    let archive = dir.path().join("mixed-archive.db");
    let report = import(Some(app.db()), &archive, &file, &ImportOptions::new(false)).await;
    match &report.outcome {
        Outcome::Refused(r) => {
            assert_eq!(r.code, "ANCHOR_MISMATCH", "{r}");
            assert_eq!(r.line, Some(2), "the foreign document's line: {r}");
        }
        other => panic!("a mixed file must be refused, got {other:?}"),
    }
    assert!(!archive.exists(), "nothing archived");
}

#[tokio::test]
async fn the_archive_holds_exactly_what_the_ledger_issued() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("oracle.db");
    let cfg =
        AppConfig::from_toml(&cfg_toml(&db_path.display().to_string().replace('\\', "/"))).unwrap();
    let app = App::boot(cfg).await.unwrap();
    issue_a_day(&app).await;
    prro::db::invariant_scan::assert_clean(app.db()).await;
    let before = tables(app.db()).await;

    // The test-support exporter: the production mapping, the format's own writer.
    let ledger = ledger_documents(app.db(), FN).await.unwrap();
    assert_eq!(ledger.len(), 7, "open, sale, BEGIN, sale, return, END, Z");
    let records: Vec<Record> = ledger
        .iter()
        .map(|doc| match record_from_ledger(doc) {
            Mapped::Record(record) => *record,
            other => panic!("lnd {}: {other:?}", doc.lnd),
        })
        .collect();
    let file = export_file(dir.path(), &records);

    let archive = dir.path().join("oracle-archive.db");
    let report = import(Some(app.db()), &archive, &file, &ImportOptions::new(false)).await;
    assert!(
        matches!(report.outcome, Outcome::Imported { added: 7, .. }),
        "{:?}",
        report.outcome
    );
    let plan = report.plan.as_ref().unwrap();
    assert_eq!(
        plan.anchor,
        Anchor::Ledger,
        "the tip is a document this gateway issued"
    );
    assert!(
        plan.chain.gaps.is_empty(),
        "one unbroken chain: {:?}",
        plan.chain.gaps
    );
    assert_eq!(plan.chain.starts_after, None, "from the register's genesis");
    assert_eq!(plan.unchecked_claims, 0);
    assert_eq!(
        plan.issued_offline,
        ledger
            .iter()
            .filter(|d| d.offline_dps_code.is_some())
            .count() as u64
    );
    assert!(plan.issued_offline >= 3, "the offline session's documents");

    // Exactly what the ledger issued.
    let ReadOpen::Open { pool, .. } = store::open_for_reading(&archive).await.unwrap() else {
        panic!("the archive exists");
    };
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        Vec<u8>,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
    )> = sqlx::query_as(
        "SELECT content_sha256, kind, status, fiscal_id, z_number, signed_bytes, xml_bytes, \
         answer_bytes FROM archive_documents ORDER BY file_line",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), ledger.len());
    for (row, doc) in rows.iter().zip(&ledger) {
        let (hash, kind, status, fiscal_id, z, signed, xml, answer) = row;
        assert_eq!(
            Some(hash),
            doc.unsigned_xml_sha256.as_ref(),
            "lnd {}",
            doc.lnd
        );
        assert_eq!(kind, kind_of(&doc.doc_type).as_str(), "lnd {}", doc.lnd);
        assert_eq!(status, "ISSUED");
        assert_eq!(
            fiscal_id,
            &doc.offline_dps_code
                .clone()
                .or(doc.server_fiscal_no.clone())
        );
        assert_eq!(z, &doc.z_report_number);
        assert_eq!(signed, &doc.signed_xml);
        assert_eq!(xml, &doc.payload_xml);
        assert_eq!(answer, &doc.kvt1_raw);
        let recomputed: [u8; 32] = Sha256::digest(doc.payload_xml.as_ref().unwrap()).into();
        assert_eq!(hash[..], recomputed[..]);
    }
    pool.close().await;

    // The ledger is untouched, and still clean.
    assert_eq!(
        tables(app.db()).await,
        before,
        "the main database's tables changed"
    );
    prro::db::invariant_scan::assert_clean(app.db()).await;
    let audit: Vec<String> =
        sqlx::query_scalar("SELECT event_type FROM audit_log WHERE entity_type = 'archive'")
            .fetch_all(app.db())
            .await
            .unwrap();
    assert_eq!(audit, vec!["ARCHIVE_IMPORTED"]);
}
