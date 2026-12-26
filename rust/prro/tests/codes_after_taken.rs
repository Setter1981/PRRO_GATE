//! The one request for offline codes right after a person's action took a register into work
//! (`services::offline_sync::auto_replenish`, bd `PRRO_GATE-ozrm`).
//!
//! What is pinned:
//!
//! * the rule: every condition of the periodic request but the shift;
//! * a register ADDED is asked for only when it is new on both sides — no document in the ledger,
//!   and the tax service's latest check read as "no document of this register";
//! * an ADOPTION asks once, the shift closed, and only when it adopted something; the action's
//!   answer says what the request came to; with the service stopped nothing is asked;
//! * "not asked" is one Info row that does not hide a stop of the automation.
//!
//! The running service's loop over a register added beside it: `tests/hot_add_register.rs`.

mod admin_ui_common;
mod common;
mod operator_actions_common;

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::scripted_dps::{DpsCall, ScriptedDps};
use operator_actions_common::{add_test_cashier, rows, sign_in, stand, Service, Stand, FN};
use prro::admin::AdoptRegisterOutcome;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Severity, ShiftState};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::{audit_log, node_state};
use prro::operator_actions::{ActionOutcome, Entry, OperatorAction};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::offline_sync::auto_replenish::{
    ask_once_after_added, ask_once_after_adoption, decide, decide_after_taken, is_stopped,
    tick_for_register, Decision, Facts, Failure, Memory, Outcome, Settings, Why, AUDIT_ENTITY,
    EVENT_AFTER_TAKEN_NOT_ASKED, EVENT_ATTEMPT, EVENT_FORK_SUSPECTED, EVENT_GRANTED, EVENT_REFUSED,
};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::dto::{CheckAck, OfflineCodesResponse, StatusSnapshot};
use prro::transports::dps::error::DpsError;
use prro::App;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

const CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ─── the rule (pure) ───────────────────────────────────────────────────────

fn settings() -> Settings {
    Settings {
        enabled: true,
        min_free: 50,
        batch: 500,
        check_every: Duration::from_secs(300),
        backoff: Duration::from_secs(3600),
        reach_timeout: Duration::from_millis(200),
    }
}

/// A register just taken into work: no codes, no shift.
fn taken() -> Facts {
    Facts {
        offline_enabled: true,
        mode: NodeMode::Online,
        shift_state: ShiftState::Closed,
        undrained: 0,
        fence_active: false,
        free_codes: 0,
        dead_codes: 0,
        register_min: 0,
        register_max: 0,
        stopped: false,
    }
}

#[test]
fn the_shift_does_not_matter_after_a_register_was_taken() {
    for shift_state in [
        ShiftState::Created,
        ShiftState::Opening,
        ShiftState::OpenedLocalPendingDrain,
        ShiftState::Opened,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closing,
        ShiftState::Closed,
        ShiftState::RequiresManualReconciliation,
        ShiftState::Error,
    ] {
        let facts = Facts {
            shift_state,
            ..taken()
        };
        assert_eq!(
            decide_after_taken(&settings(), &facts),
            Decision::Request { size: 500 },
            "{shift_state:?}"
        );
        let periodic = match shift_state {
            ShiftState::Opened => Decision::Request { size: 500 },
            _ => Decision::No(Why::ShiftNotOpened),
        };
        assert_eq!(decide(&settings(), &facts), periodic, "{shift_state:?}");
    }
}

#[test]
fn each_other_condition_still_refuses() {
    let off = Settings {
        enabled: false,
        ..settings()
    };
    assert_eq!(
        decide_after_taken(&off, &taken()),
        Decision::No(Why::Disabled)
    );
    for (facts, why) in [
        (
            Facts {
                offline_enabled: false,
                ..taken()
            },
            Why::RegisterOfflineDisabled,
        ),
        (
            Facts {
                stopped: true,
                ..taken()
            },
            Why::Stopped,
        ),
        (
            Facts {
                mode: NodeMode::Offline,
                ..taken()
            },
            Why::NotOnline,
        ),
        (
            Facts {
                mode: NodeMode::Blocked,
                ..taken()
            },
            Why::NotOnline,
        ),
        (
            Facts {
                undrained: 1,
                ..taken()
            },
            Why::UndrainedBacklog,
        ),
        (
            Facts {
                fence_active: true,
                ..taken()
            },
            Why::DocumentInFlight,
        ),
        (
            Facts {
                free_codes: 51,
                ..taken()
            },
            Why::EnoughCodes,
        ),
        (
            Facts {
                register_max: 50,
                ..taken()
            },
            Why::BatchNotAboveThreshold,
        ),
        (
            Facts {
                dead_codes: 1950,
                ..taken()
            },
            Why::DeadCodesFillTheRequest,
        ),
    ] {
        assert_eq!(
            decide_after_taken(&settings(), &facts),
            Decision::No(why),
            "{facts:?}"
        );
    }
}

// ─── against a database and a scripted tax service ─────────────────────────

/// A register just taken into work — ONLINE, no shift, no codes, no document — and a tax service.
struct Fresh {
    _dir: tempfile::TempDir,
    app: App,
    dps: Arc<ScriptedDps>,
}

async fn fresh() -> Fresh {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("taken.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let cfg = AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
         secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \
         \"127.0.0.1:8443\"\n"
    ))
    .unwrap();
    let app = App::boot(cfg).await.unwrap();
    fn_repo::insert(
        app.db(),
        &NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "13667753".into(),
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
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .unwrap();
    Fresh {
        _dir: dir,
        app,
        dps: scripted(),
    }
}

fn scripted() -> Arc<ScriptedDps> {
    Arc::new(ScriptedDps::new(
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ))
}

/// A key with a certificate: the question about the latest check can be signed.
fn key() -> SigningContext {
    let mut ctx = common::det_signing_ctx();
    ctx.session = SigningSession::new_for_test("operator-1".into(), [7u8; 32], CERT_DER.to_vec());
    ctx
}

struct Reach(bool);
#[async_trait]
impl DpsReachability for Reach {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.0
    }
}

impl Fresh {
    async fn added(&self) -> Outcome {
        self.added_with(&settings(), true).await
    }

    async fn added_with(&self, settings: &Settings, reachable: bool) -> Outcome {
        let reach = Reach(reachable);
        let dps = self.dps.as_ref();
        ask_once_after_added(&self.app, dps, &key(), Some(&reach), settings, FN).await
    }

    async fn adopted(&self) -> Outcome {
        let dps = self.dps.as_ref();
        ask_once_after_adoption(&self.app, dps, &key(), Some(&Reach(true)), &settings(), FN).await
    }

    /// The periodic look.
    async fn periodic(&self) -> Outcome {
        tick_for_register(
            &self.app,
            self.dps.as_ref(),
            &key(),
            Some(&Reach(true)),
            &settings(),
            FN,
            &mut Memory::default(),
            Instant::now(),
        )
        .await
    }

    async fn shift(&self, state: &str) {
        sqlx::query("UPDATE node_state SET shift_state = ? WHERE fiscal_number = ?")
            .bind(state)
            .bind(FN)
            .execute(self.app.db())
            .await
            .unwrap();
    }

    /// The automation's rows: the event and its `cause`.
    async fn automation(&self) -> Vec<(String, Option<String>)> {
        sqlx::query_as(
            "SELECT event_type, json_extract(event_payload_json, '$.cause') FROM audit_log \
             WHERE entity_type = ? AND entity_id = ? ORDER BY audit_id",
        )
        .bind(AUDIT_ENTITY)
        .bind(FN)
        .fetch_all(self.app.db())
        .await
        .unwrap()
    }

    /// The payloads of the "not asked" rows, each Info and under the register's own entity.
    async fn not_asked(&self) -> Vec<serde_json::Value> {
        let found: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT entity_type, entity_id, severity, event_payload_json FROM audit_log \
             WHERE event_type = ? ORDER BY audit_id",
        )
        .bind(EVENT_AFTER_TAKEN_NOT_ASKED)
        .fetch_all(self.app.db())
        .await
        .unwrap();
        (found.into_iter())
            .map(|(entity, id, severity, payload)| {
                assert_eq!(
                    (entity.as_str(), id.as_str(), severity.as_str()),
                    ("node_state", FN, "INFO")
                );
                serde_json::from_str(&payload).unwrap()
            })
            .collect()
    }
}

fn granted(count: usize) -> Result<OfflineCodesResponse, DpsError> {
    Ok(OfflineCodesResponse {
        codes: (0..count).map(|i| format!("code-{i}")).collect(),
    })
}

fn refused(code: i32) -> DpsError {
    DpsError::Server {
        code,
        message: "no".into(),
    }
}

/// `(questions about the latest check, requests for codes)` the tax service got.
fn asked(dps: &ScriptedDps) -> (usize, usize) {
    let calls = dps.calls();
    let last = |c: &&DpsCall| matches!(c, DpsCall::LastChk(_));
    let codes = |c: &&DpsCall| matches!(c, DpsCall::AskCodes(_));
    (
        calls.iter().filter(last).count(),
        calls.iter().filter(codes).count(),
    )
}

struct StubRawSigner;
impl RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// Another program's last document — its Z report No. 41 — as the tax service gives it.
fn another_programs_z() -> CheckAck {
    let xml = format!(
        "<RQ V='1'><DAT FN='{FN}' TN='12345678' DI='9' ZN='41' V='1'><Z NO='41'></Z>\
         <TS>20261212200000</TS></DAT><MAC>ab</MAC></RQ>"
    );
    let signer = StubRawSigner;
    let data_sign = CmsSigner {
        cert_der: CERT_DER,
        signer: &signer,
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
    .sign_with(
        xml.as_bytes(),
        CmsBuildOptions {
            attached: true,
            signing_time: Some(std::time::SystemTime::now()),
        },
    )
    .expect("attached CMS")
    .cms_der;
    CheckAck {
        id: "WC-1".into(),
        id_sign: vec![],
        data_sign,
    }
}

fn row(event: &str, cause: &str) -> (String, Option<String>) {
    (event.to_string(), Some(cause.to_string()))
}

#[tokio::test]
async fn added_register_with_no_document_asks_once() {
    let r = fresh().await;
    r.dps.push_last(Err(DpsError::NotFound));
    r.dps.push_ask_codes(granted(60));

    assert_eq!(r.added().await, Outcome::Granted { inserted: 60 });

    assert_eq!(asked(&r.dps), (1, 1), "one question, one request");
    let cause = "after_register_added";
    assert_eq!(
        r.automation().await,
        vec![row(EVENT_ATTEMPT, cause), row(EVENT_GRANTED, cause)]
    );
    assert!(r.not_asked().await.is_empty());
    // The chain starts from the request.
    let node = node_state::get(r.app.db(), FN).await.unwrap().unwrap();
    assert!(node.last_known_unsigned_xml_sha256.is_some());
    assert!(!is_stopped(r.app.db(), FN).await.unwrap());
}

/// Only "no document of this register" passes: another program's document, a check that cannot be
/// opened, no answer, a refusal — nothing is asked for, one Info row says why.
#[tokio::test]
async fn added_register_with_a_check_or_no_answer_asks_nothing() {
    for (answer, reading) in [
        (Ok(another_programs_z()), "foreign"),
        (Ok(common::ack("WC-2")), "says_nothing"),
        (Err(DpsError::Transport("reset".into())), "no_answer"),
        (Err(refused(-9)), "refused"),
    ] {
        let r = fresh().await;
        let shown = format!("{answer:?}");
        r.dps.push_last(answer);
        r.dps.push_ask_codes(granted(60));

        let outcome = r.added().await;

        assert_eq!(outcome, Outcome::NotAsked(Why::NotSaidToBeNew), "{shown}");
        assert_eq!(asked(&r.dps), (1, 0), "{shown}");
        assert!(r.automation().await.is_empty(), "{shown}");
        assert_eq!(
            r.not_asked().await,
            vec![serde_json::json!({
                "why": "not_said_to_be_new",
                "cause": "after_register_added",
                "reading": reading,
            })],
            "{shown}"
        );
    }
}

/// A register with a document here, in any state, is not a new one: the tax service is not even
/// asked. A tax service that is not there, and a gateway with the setting off: no question either.
#[tokio::test]
async fn added_register_that_may_not_ask_puts_no_question() {
    let r = fresh().await;
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical) \
         VALUES (randomblob(16), randomblob(16), ?, 1, 'SELL', 'ABORTED', 'b', 't', 'ONLINE', \
            '2026-12-08T12:00:00Z', '{}', randomblob(32))",
    )
    .bind(FN)
    .execute(r.app.db())
    .await
    .unwrap();
    assert_eq!(r.added().await, Outcome::NotAsked(Why::LedgerHasDocuments));

    let away = fresh().await;
    assert_eq!(
        away.added_with(&settings(), false).await,
        Outcome::Unreachable
    );
    let why = |rows: Vec<serde_json::Value>| rows[0]["why"].as_str().unwrap().to_string();
    assert_eq!(why(r.not_asked().await), "ledger_has_documents");
    assert_eq!(why(away.not_asked().await), "unreachable");

    // The setting off: the gateway asks for no codes by itself, and says nothing about it.
    let off = fresh().await;
    let disabled = Settings {
        enabled: false,
        ..settings()
    };
    assert_eq!(
        off.added_with(&disabled, true).await,
        Outcome::NotAsked(Why::Disabled)
    );
    assert!(off.not_asked().await.is_empty());
    for register in [&r, &away, &off] {
        assert!(register.dps.calls().is_empty());
        assert!(register.automation().await.is_empty());
    }
}

#[tokio::test]
async fn adoption_asks_once_with_the_shift_closed() {
    let r = fresh().await;
    // The periodic look asks for nothing: the shift is not open.
    assert_eq!(r.periodic().await, Outcome::NotAsked(Why::ShiftNotOpened));
    r.dps.push_ask_codes(granted(60));

    assert_eq!(r.adopted().await, Outcome::Granted { inserted: 60 });

    assert_eq!(asked(&r.dps), (0, 1), "the adoption has asked already");
    let cause = "after_adoption";
    assert_eq!(
        r.automation().await,
        vec![row(EVENT_ATTEMPT, cause), row(EVENT_GRANTED, cause)]
    );
}

/// A refusal is not asked again: not by the periodic look while the shift is closed; it goes on once
/// the shift is open, its rows without a cause.
#[tokio::test]
async fn a_refusal_is_not_retried() {
    let r = fresh().await;
    r.dps.push_ask_codes(Err(refused(-9)));
    assert_eq!(r.adopted().await, Outcome::Failed(Failure::Refused));
    let cause = "after_adoption";
    let first = vec![row(EVENT_ATTEMPT, cause), row(EVENT_REFUSED, cause)];
    assert_eq!(r.automation().await, first);

    assert_eq!(r.periodic().await, Outcome::NotAsked(Why::ShiftNotOpened));
    assert_eq!(asked(&r.dps), (0, 1));

    r.shift("OPENED").await;
    r.dps.push_ask_codes(granted(60));
    assert_eq!(r.periodic().await, Outcome::Granted { inserted: 60 });
    let mut all = first;
    all.push((EVENT_ATTEMPT.to_string(), None));
    all.push((EVENT_GRANTED.to_string(), None));
    assert_eq!(r.automation().await, all);
}

/// The stop is read off the automation's latest row: "not asked" is written elsewhere, and the
/// register stays stopped — for the periodic look too.
#[tokio::test]
async fn a_not_asked_row_does_not_lift_a_stop() {
    let r = fresh().await;
    audit_log::append(
        r.app.db(),
        AUDIT_ENTITY,
        FN,
        EVENT_FORK_SUSPECTED,
        Severity::Critical,
        None,
        Some(r#"{"accepted_lnd":null}"#),
    )
    .await
    .unwrap();

    assert_eq!(r.adopted().await, Outcome::NotAsked(Why::Stopped));

    assert_eq!(
        r.not_asked().await,
        vec![serde_json::json!({ "why": "stopped", "cause": "after_adoption" })]
    );
    assert!(is_stopped(r.app.db(), FN).await.unwrap(), "still stopped");
    r.shift("OPENED").await;
    assert_eq!(r.periodic().await, Outcome::NotAsked(Why::Stopped));
    assert!(r.dps.calls().is_empty());
}

// ─── the adoption, through the running service's action runner ─────────────

/// A register that can be adopted: ONLINE, its shift closed, no document, a cashier; the automatic
/// request on.
async fn adoptable() -> Stand {
    let mut stand = stand(false).await;
    stand.cfg.offline.auto_replenish_codes = true;
    sqlx::query("UPDATE node_state SET shift_state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    add_test_cashier(&stand);
    stand
}

fn adopt(dry_run: bool) -> OperatorAction {
    OperatorAction::AdoptRegister {
        fiscal_number: FN.into(),
        next_z_number: None,
        dry_run,
        resume_after_other_program: false,
    }
}

/// The adoption's two questions: the shift there, the latest check.
fn answers(dps: &ScriptedDps, open_shift: bool, last: Result<CheckAck, DpsError>) {
    dps.push_status(Ok(StatusSnapshot {
        open_shift,
        online: true,
        last_signer: "other-program".into(),
    }));
    dps.push_last(last);
}

/// The request follows the adoption in the same action, once its lease is given back, and both
/// entrances say what it came to: the command line's report here, the page in the next test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_in_the_service_says_how_many_codes_came() {
    let stand = adoptable().await;
    let dps = scripted();
    answers(&dps, false, Ok(another_programs_z()));
    dps.push_ask_codes(granted(60));
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;

    let result = service
        .runner
        .run_in_service(adopt(false), Entry::ControlChannel)
        .await;

    assert!(
        matches!(
            &result,
            Ok(ActionOutcome::RegisterAdopted(
                AdoptRegisterOutcome::Adopted {
                    codes_after: Some(Outcome::Granted { inserted: 60 }),
                    ..
                }
            ))
        ),
        "{result:?}"
    );
    let report = prro::operator_actions::report("adopt-register", &result);
    assert_eq!(
        report.stdout.last().unwrap(),
        "ADMIN_ADOPT_REGISTER NOTE offline codes: new codes received: 60"
    );
    assert_eq!(asked(&dps), (1, 1));
    let attempts = rows(&stand.pool, EVENT_ATTEMPT).await;
    assert_eq!(attempts.len(), 1, "{attempts:?}");
    assert!(attempts[0].2.contains("after_adoption"), "{attempts:?}");
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_says_how_many_codes_came_after_an_adoption() {
    use admin_ui_common::{post, send};
    let stand = adoptable().await;
    let dps = scripted();
    answers(&dps, false, Ok(another_programs_z()));
    dps.push_ask_codes(granted(60));
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;

    let path = format!("/kasa/{FN}/obsluhovuvannia/adopt-register");
    let form = [("csrf", csrf.as_str()), ("confirm", "1")];
    let r = send(&router, post(&path, Some(&cookie), &form)).await;

    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body
            .contains("Тепер можна відкривати зміну. Офлайн-коди: отримано нових: 60."),
        "{}",
        r.body
    );
    service.stop().await;
}

/// Nothing adopted — a dry run, a refusal, no document there, the chain already in step — asks for
/// nothing and writes nothing about codes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_adoption_outcomes_ask_nothing() {
    let stand = adoptable().await;
    let dps = scripted();
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let run = |dry_run: bool| {
        service
            .runner
            .run_in_service(adopt(dry_run), Entry::ControlChannel)
    };
    let latest = another_programs_z();

    answers(&dps, false, Ok(latest.clone()));
    let dry = run(true).await;
    assert!(
        matches!(
            dry,
            Ok(ActionOutcome::RegisterAdopted(
                AdoptRegisterOutcome::DryRun { .. }
            ))
        ),
        "{dry:?}"
    );
    answers(&dps, true, Ok(latest.clone()));
    assert!(run(false).await.is_err(), "a shift is open there");
    answers(&dps, false, Err(DpsError::NotFound));
    let genesis = run(false).await;
    assert!(
        matches!(
            genesis,
            Ok(ActionOutcome::RegisterAdopted(
                AdoptRegisterOutcome::Genesis { .. }
            ))
        ),
        "{genesis:?}"
    );
    // The chain already stands on that document.
    let seed = prro::services::reconciliation::boot_phase::last_chk_content_hash(&latest.data_sign);
    sqlx::query("UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?")
        .bind(&seed.expect("the check opens")[..])
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    answers(&dps, false, Ok(latest));
    let in_step = run(false).await;
    assert!(
        matches!(
            in_step,
            Ok(ActionOutcome::RegisterAdopted(
                AdoptRegisterOutcome::AlreadyInStep { .. }
            ))
        ),
        "{in_step:?}"
    );

    assert_eq!(asked(&dps).1, 0, "no request for codes");
    for event in [EVENT_ATTEMPT, EVENT_AFTER_TAKEN_NOT_ASKED] {
        assert!(rows(&stand.pool, event).await.is_empty(), "{event}");
    }
    service.stop().await;
}
