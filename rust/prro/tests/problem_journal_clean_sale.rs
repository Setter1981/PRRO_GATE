//! The problem journal on a clean day: an ordinary online sale the tax service ACCEPTS is not
//! a problem. Driven through the live binding (`production_write_path_with_clock`) exactly as
//! the ingress handler drives it — SHIFT_OPEN, then one SELL — against a stub tax service that
//! accepts both; then the journal's collection tick reads the audit log the send stage wrote.
//!
//! The send stage writes an INFO `STAGE_SEND_INTENT_MARKED` row before every wire send. Read
//! as a problem it would become a "possible gateway defect" row tied to the receipt, wake the
//! telemetry report loop, and at consent level 2 export the receipt itself as a "case".

//!
//! The rule the journal's audit reader follows, pinned here for every send-stage event the
//! gateway writes: **an audit row is a problem iff it is written at WARNING or above; a
//! `STAGE_SEND_*` row so taken is read as the tax service's answer (source DPS).** The two
//! INFO send-stage rows — the intent marker and the accepted answer — never are.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, Severity, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::audit_log;
use prro::db::repositories::ingress_inbox::{
    self as inbox, InboxInsertOutcome, InboxRow, NewInboxEntry,
};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::problems::journal::{Journal, Thresholds};
use prro::problems::{store, ProblemClass};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::write_path::stage_sign::SigningContext;
use prro::telemetry::build::{self, Inputs};
use prro::telemetry::TelemetryHandle;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000001";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
const SFN_OPEN: &str = "DPS-SFN-OPEN";
const SFN_SELL: &str = "DPS-SFN-SELL-1";
/// Real DER DSTU-4145 cert so the binding's per-FN `build_fn_sign` succeeds.
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ── the stand: boot, one register, one cashier, a stub tax service that accepts ──────────────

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
listen  = "127.0.0.1:8444"
"#
    )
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

fn kvt1(sfn: &str) -> CheckAck {
    CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

/// `send_chk` accepts each document in order; `last_chk` answers its KVT1 evidence.
fn accepting_dps(sfns: &[&str]) -> Arc<dyn DpsChannel> {
    let sends = sfns.iter().map(|s| Ok(ack(s))).collect::<Vec<_>>();
    let lasts = sfns.iter().map(|s| Ok(kvt1(s))).collect::<Vec<_>>();
    Arc::new(StubDpsChannel::with_queue(sends).with_last_chk_queue(lasts))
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
        business_ts: Some("2026-06-09T12:00:00Z".into()),
        total_sum_kop: total,
    }
}

async fn drive(
    wp: &dyn WritePathEntry,
    pool: &SqlitePool,
    entry: NewInboxEntry,
) -> Result<FiscalOutcome, FiscalError> {
    let row: InboxRow = match inbox::insert(pool, &entry).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    };
    wp.fiscalize(&row).await
}

struct Stand {
    _dir: tempfile::TempDir,
    /// The same configuration the gateway booted with (the telemetry handle reads it).
    cfg: AppConfig,
    app: App,
    sale_doc: Vec<u8>,
    sale_lnd: i64,
}

/// Boot, open a shift online and make one ordinary online sale the tax service accepts.
async fn accepted_online_sale() -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("clean.db");
    let toml_text = cfg_toml(&db_path.display().to_string().replace('\\', "/"));
    let app = App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap();
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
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
    .expect("seed FN config");
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.into(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: "/tmp/k1.dat".into(),
            key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
        },
    )
    .await
    .expect("seed operator");
    let registry = BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        accepting_dps(&[SFN_OPEN, SFN_SELL]),
        &FixtureLoader,
    )
    .await
    .expect("build_from_db");
    // The post-reconcile boot baseline: Online, no open shift.
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) \
         VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .unwrap();
    let write_path = production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(prro::services::time_budget::FixedClock::from_rfc3339(
            "2026-06-09T12:30:00Z",
        )),
    );

    let open = drive(
        &*write_path,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-clean-OPEN", None),
    )
    .await
    .expect("SHIFT_OPEN accepted");
    assert_eq!(open.document_state, DocState::Ack, "SHIFT_OPEN issued");
    let sale = drive(
        &*write_path,
        app.db(),
        entry("SELL", SELL_PAYLOAD, "idem-clean-SELL", Some(TOTAL_KOP)),
    )
    .await
    .expect("SELL accepted");
    assert_eq!(sale.document_state, DocState::Ack, "the sale is issued");
    let sale_doc = sale.document_id.as_bytes().to_vec();
    let sale_lnd: i64 =
        sqlx::query_scalar("SELECT lnd FROM fiscal_documents WHERE document_id = ?")
            .bind(&sale_doc[..])
            .fetch_one(app.db())
            .await
            .unwrap();
    prro::db::invariant_scan::assert_clean(app.db()).await;
    Stand {
        _dir: dir,
        cfg,
        app,
        sale_doc,
        sale_lnd,
    }
}

fn thresholds() -> Thresholds {
    Thresholds::from_cfg(&prro::config::ProblemsCfg::default())
}

fn journal(pool: &SqlitePool) -> Journal {
    Journal::new(
        pool.clone(),
        thresholds(),
        Arc::new(prro::services::time_budget::SystemClock),
    )
}

async fn count_audit(pool: &SqlitePool, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

// ── an accepted online sale is not a problem ─────────────────────────────────────────────────

#[tokio::test]
async fn an_accepted_online_sale_leaves_no_send_stage_row_and_no_our_defect_in_the_journal() {
    let s = accepted_online_sale().await;
    let pool = s.app.db();
    // The scenario really did go through the send stage: one intent marker and one accepted
    // answer per document (SHIFT_OPEN + SELL).
    assert_eq!(count_audit(pool, "STAGE_SEND_INTENT_MARKED").await, 2);
    assert_eq!(count_audit(pool, "STAGE_SEND_RESULT").await, 2);

    let summary = journal(pool).tick().await.unwrap();
    let rows = store::list(pool, None).await.unwrap();

    let send_rows: Vec<String> = rows
        .iter()
        .filter(|r| r.fiscal_number == FN && r.kind.starts_with("STAGE_SEND_"))
        .map(brief)
        .collect();
    assert_eq!(
        send_rows,
        Vec::<String>::new(),
        "an accepted send is not a problem"
    );
    let ours: Vec<String> = rows
        .iter()
        .filter(|r| r.class() == ProblemClass::OurDefect)
        .map(brief)
        .collect();
    assert_eq!(
        ours,
        Vec::<String>::new(),
        "an accepted sale is no 'possible gateway defect'"
    );
    assert_eq!(
        summary.new_our_defects, 0,
        "the telemetry report loop is not woken by an accepted sale"
    );
    let tied: Vec<String> = rows
        .iter()
        .filter(|r| r.last_document_id.as_deref() == Some(&s.sale_doc[..]))
        .map(brief)
        .collect();
    assert_eq!(
        tied,
        Vec::<String>::new(),
        "no journal row is tied to the accepted receipt (lnd {})",
        s.sale_lnd
    );
    // A clean day leaves the journal empty.
    let all: Vec<String> = rows.iter().map(brief).collect();
    assert_eq!(all, Vec::<String>::new(), "nothing at all is recorded");
}

/// A journal row in one line: `source/kind/code/register xcount CLASS`.
fn brief(r: &store::ProblemRow) -> String {
    format!(
        "{}/{}/{}/{} x{} {}",
        r.source,
        r.kind,
        r.code,
        r.fiscal_number,
        r.count,
        r.class().as_str()
    )
}

/// After the journal has read an accepted online sale, the telemetry report — at level 1 and at
/// level 2 — names no problem about it and carries no "case" with its contents.
#[tokio::test]
async fn the_telemetry_report_has_no_entry_and_no_case_for_an_accepted_online_sale() {
    let s = accepted_online_sale().await;
    let pool = s.app.db();
    journal(pool).tick().await.unwrap();
    let handle = TelemetryHandle::new(
        &s.cfg,
        Arc::new(tokio::sync::Notify::new()),
        chrono::Utc::now() - chrono::Duration::hours(1),
    );
    for level in [1u8, 2] {
        let built = build::build(
            pool,
            Inputs {
                handle: &handle,
                level,
                now: chrono::Utc::now(),
                refusals_before: &BTreeMap::new(),
                clock: None,
            },
        )
        .await
        .unwrap();
        let report = &built.report;
        let text = String::from_utf8(built.json.clone()).unwrap();
        let about_the_sale: Vec<String> = report
            .problems
            .iter()
            .filter(|p| {
                p.kind.starts_with("STAGE_SEND_")
                    || p.class == ProblemClass::OurDefect.as_str()
                    || p.document
                        .as_ref()
                        .is_some_and(|d| d.local_number == s.sale_lnd)
            })
            .map(|p| {
                format!(
                    "{}/{}/{} {} doc {:?}",
                    p.source,
                    p.kind,
                    p.code,
                    p.class,
                    p.document.as_ref().map(|d| d.local_number)
                )
            })
            .collect();
        assert_eq!(
            about_the_sale,
            Vec::<String>::new(),
            "level {level}: the report names the accepted sale as a problem"
        );
        match level {
            1 => assert!(report.cases.is_none(), "no cases at level 1"),
            _ => {
                let cases: Vec<String> = report
                    .cases
                    .as_ref()
                    .expect("level 2 carries a case list")
                    .iter()
                    .map(|c| {
                        format!(
                            "case {} lnd {}",
                            c.problem_fingerprint, c.document.local_number
                        )
                    })
                    .collect();
                assert_eq!(
                    cases,
                    Vec::<String>::new(),
                    "level {level}: the accepted sale must not leave as a case"
                );
            }
        }
        let leaked: Vec<&str> = ["Test item", SFN_SELL]
            .into_iter()
            .filter(|content| text.contains(content))
            .collect();
        assert_eq!(
            leaked,
            Vec::<&str>::new(),
            "level {level}: content of the accepted sale left in the report"
        );
    }
}

// ── the rule, pinned for every send-stage event the gateway writes ───────────────────────────

/// Every `STAGE_SEND_*` audit event the gateway writes, the severities it is written at, and
/// whether the journal takes it as a problem. Writers: the intent marker
/// (`stage_send.rs`, INFO), the accepted answer (`append_stage_send_result_audit`, INFO) and
/// every routed answer (the `(event, severity)` tuples of `stage_send::wire_decision_from` and
/// of `error_routing::route_dps_error`, its wrapper-bug overlay) — all WARNING or above.
///
/// A new `STAGE_SEND_*` event fails `every_send_stage_event_the_gateway_writes_is_pinned`
/// until it is added here, with a decision.
const SEND_STAGE_EVENTS: &[(&str, &[Severity], bool)] = &[
    ("STAGE_SEND_INTENT_MARKED", &[Severity::Info], false),
    ("STAGE_SEND_RESULT", &[Severity::Info], false),
    ("STAGE_SEND_TRANSIENT_RETRY", &[Severity::Warning], true),
    (
        "STAGE_SEND_REJECTED",
        &[Severity::Error, Severity::Critical],
        true,
    ),
    ("STAGE_SEND_FN_NOT_REGISTERED", &[Severity::Error], true),
    ("STAGE_SEND_WRAPPER_BUG", &[Severity::Critical], true),
    ("STAGE_SEND_FISCAL_ID_MISMATCH", &[Severity::Critical], true),
    ("STAGE_SEND_DECODE_UNKNOWN", &[Severity::Warning], true),
    ("STAGE_SEND_PROBE_REQUIRED", &[Severity::Warning], true),
    ("STAGE_SEND_NODE_BLOCKED", &[Severity::Critical], true),
    ("STAGE_SEND_OPERATOR_ESCALATION", &[Severity::Error], true),
    ("STAGE_SEND_MAC_HASH_MISMATCH", &[Severity::Warning], true),
];

/// Every `"STAGE_SEND_…"` string literal in the gateway's sources (this crate and the domain
/// crate).
fn send_stage_names_in_source() -> BTreeSet<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = vec![root.join("src"), root.join("../prro-domain/src")];
    let mut found = BTreeSet::new();
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = e.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for (at, _) in text.match_indices("\"STAGE_SEND_") {
                let rest = &text[at + 1..];
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                    .collect();
                if name.len() > "STAGE_SEND_".len() && rest[name.len()..].starts_with('"') {
                    found.insert(name);
                }
            }
        }
    }
    found
}

#[test]
fn every_send_stage_event_the_gateway_writes_is_pinned() {
    let pinned: BTreeSet<String> = SEND_STAGE_EVENTS
        .iter()
        .map(|(e, _, _)| e.to_string())
        .collect();
    let in_source = send_stage_names_in_source();
    assert_eq!(
        in_source, pinned,
        "the gateway's STAGE_SEND_* events changed: decide for each new one whether the \
         problem journal takes it (it does iff it is written at WARNING or above), then pin it \
         in SEND_STAGE_EVENTS"
    );
    for (event, severities, journalled) in SEND_STAGE_EVENTS {
        assert_eq!(
            *journalled,
            severities.iter().all(|s| *s != Severity::Info),
            "{event}: the table follows the rule — a problem iff written at WARNING or above"
        );
    }
}

#[tokio::test]
async fn the_journal_takes_a_send_stage_row_iff_it_is_written_at_warning_or_above() {
    let dir = tempfile::tempdir().unwrap();
    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .unwrap();
    fn_cfg::insert(
        &pool,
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
    let id = uuid::Uuid::from_u128(0x5E4D);
    let mut req = *id.as_bytes();
    req[15] ^= 0xEE;
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
             state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
             payload_sha256_canonical) \
         VALUES (?, ?, ?, 1, 'SELL', 'ACK', 'b', 't', 'ONLINE', '2026-12-09T06:15:00Z', '{}', ?)",
    )
    .bind(&id.as_bytes()[..])
    .bind(&req[..])
    .bind(FN)
    .bind(&[0u8; 32][..])
    .execute(&pool)
    .await
    .unwrap();
    let entity = format!("DocumentId({id})");

    // Each event at the severities it is written at, and once more at INFO.
    let mut expected: BTreeMap<&str, i64> = BTreeMap::new();
    for (event, severities, _) in SEND_STAGE_EVENTS {
        let mut written: Vec<Severity> = severities.to_vec();
        if !written.contains(&Severity::Info) {
            written.push(Severity::Info);
        }
        for severity in written {
            audit_log::append(
                &pool,
                "fiscal_document",
                &entity,
                event,
                severity,
                None,
                Some(r#"{"attempt_no":1}"#),
            )
            .await
            .unwrap();
            if severity != Severity::Info {
                *expected.entry(event).or_default() += 1;
            }
        }
    }
    journal(&pool).tick().await.unwrap();
    let rows = store::list(&pool, None).await.unwrap();

    for (event, _, journalled) in SEND_STAGE_EVENTS {
        let of_event: Vec<String> = rows
            .iter()
            .filter(|r| r.kind == *event)
            .map(brief)
            .collect();
        if *journalled {
            let want = format!("DPS/{event}//{FN} x{}", expected[event]);
            assert_eq!(
                of_event
                    .iter()
                    .map(|b| b.rsplit_once(' ').unwrap().0)
                    .collect::<Vec<_>>(),
                vec![want.as_str()],
                "{event}: one problem, the tax service's answer, counted only at WARNING or above"
            );
            let r = rows.iter().find(|r| r.kind == *event).unwrap();
            assert_eq!(r.last_document_id.as_deref(), Some(&id.as_bytes()[..]));
        } else {
            assert_eq!(
                of_event,
                Vec::<String>::new(),
                "{event} is written at INFO and is never a problem"
            );
        }
    }
    let journalled: BTreeSet<&str> = SEND_STAGE_EVENTS
        .iter()
        .filter(|(_, _, j)| *j)
        .map(|(e, _, _)| *e)
        .collect();
    let recorded: BTreeSet<&str> = rows.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(recorded, journalled, "nothing else is recorded");
}
