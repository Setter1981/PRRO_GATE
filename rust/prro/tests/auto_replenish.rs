//! Offline codes asked for by the running service when a register runs low
//! (`services::offline_sync::auto_replenish`).
//!
//! Three things are pinned here:
//!
//! * **when** a request is made — ONLINE, shift OPENED, nothing of an offline session still
//!   to send, no document in flight, free codes at or below the minimum, the feature on;
//! * **what a failure means** — an answer that never came makes the automation ask for no
//!   codes while the tax service has not confirmed what it did with the request (here it is
//!   never asked: the test key cannot sign the question), across a restart, until a later
//!   document of the register has been accepted by the tax service; a fork STOPS it the same
//!   way (the settling of a lost answer by asking: `tests/codes_answer_cleared.rs`);
//! * that the automation itself moves nothing: the chain seed changes only on the replenish
//!   service's own success path.

mod common;

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use prro::config::AppConfig;
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::node_state;
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::offline_sync::auto_replenish::{
    classify, codes_in_force, decide, is_stopped, threshold, tick_for_register, Decision, Facts,
    Failure, Memory, Outcome, Schedule, Settings, Why, AUDIT_ENTITY, BATCH_CAP, EVENT_AMBIGUOUS,
    EVENT_ATTEMPT, EVENT_FORK_SUSPECTED, EVENT_GRANTED, EVENT_REFUSED, EVENT_RESUMED,
};
use prro::services::offline_sync::offline_code_replenish::ReplenishError;
use prro::services::register_health;
use prro::services::time_budget::SystemClock;
use prro::transports::dps::dto::OfflineCodesResponse;
use prro::transports::dps::error::DpsError;
use prro::App;

use common::det_signing_ctx;
use common::scripted_dps::ScriptedDps;

const FN: &str = "4000162280";
const TN: &str = "13667753";

// ─── the decision (pure) ───────────────────────────────────────────────────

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

/// A register that is running low and may ask.
fn low() -> Facts {
    Facts {
        offline_enabled: true,
        mode: NodeMode::Online,
        shift_state: ShiftState::Opened,
        undrained: 0,
        fence_active: false,
        free_codes: 10,
        dead_codes: 0,
        register_min: 0,
        register_max: 0,
        stopped: false,
    }
}

#[test]
fn a_register_running_low_asks_for_a_batch() {
    assert_eq!(decide(&settings(), &low()), Decision::Request { size: 500 });
    // With no codes at all, too.
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                free_codes: 0,
                ..low()
            }
        ),
        Decision::Request { size: 500 }
    );
}

#[test]
fn the_minimum_itself_is_low_and_one_above_it_is_not() {
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                free_codes: 50,
                ..low()
            }
        ),
        Decision::Request { size: 500 }
    );
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                free_codes: 51,
                ..low()
            }
        ),
        Decision::No(Why::EnoughCodes)
    );
}

#[test]
fn nothing_is_asked_when_the_feature_or_the_registers_offline_work_is_off() {
    let off = Settings {
        enabled: false,
        ..settings()
    };
    assert_eq!(decide(&off, &low()), Decision::No(Why::Disabled));
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                offline_enabled: false,
                ..low()
            }
        ),
        Decision::No(Why::RegisterOfflineDisabled)
    );
}

#[test]
fn only_an_online_register_asks() {
    for mode in [
        NodeMode::GoingOffline,
        NodeMode::Offline,
        NodeMode::GoingOnline,
        NodeMode::Blocked,
        NodeMode::StopMode,
        NodeMode::CryptoDegraded,
    ] {
        assert_eq!(
            decide(&settings(), &Facts { mode, ..low() }),
            Decision::No(Why::NotOnline),
            "{mode:?}"
        );
    }
}

#[test]
fn only_an_opened_shift_asks() {
    for shift_state in [
        ShiftState::Created,
        ShiftState::Opening,
        ShiftState::OpenedLocalPendingDrain,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closing,
        ShiftState::Closed,
        ShiftState::RequiresManualReconciliation,
        ShiftState::Error,
    ] {
        assert_eq!(
            decide(
                &settings(),
                &Facts {
                    shift_state,
                    ..low()
                }
            ),
            Decision::No(Why::ShiftNotOpened),
            "{shift_state:?}"
        );
    }
}

#[test]
fn a_backlog_a_document_in_flight_or_a_stop_keep_it_from_asking() {
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                undrained: 1,
                ..low()
            }
        ),
        Decision::No(Why::UndrainedBacklog)
    );
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                fence_active: true,
                ..low()
            }
        ),
        Decision::No(Why::DocumentInFlight)
    );
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                stopped: true,
                ..low()
            }
        ),
        Decision::No(Why::Stopped)
    );
}

#[test]
fn a_registers_own_minimum_and_batch_win_and_zero_means_the_general_ones() {
    // Own minimum 5: ten free codes are enough.
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                register_min: 5,
                ..low()
            }
        ),
        Decision::No(Why::EnoughCodes)
    );
    // Own minimum 200: 120 free codes are low although the general minimum is 50.
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                register_min: 200,
                free_codes: 120,
                ..low()
            }
        ),
        Decision::Request { size: 500 }
    );
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                register_max: 120,
                ..low()
            }
        ),
        Decision::Request { size: 120 }
    );
    assert_eq!(threshold(&settings(), 0), 50);
    assert_eq!(threshold(&settings(), 7), 7);
}

/// The one rule everybody who asks "how many codes" reads: the pages, the request of a person
/// without a size, the check where the numbers are saved, and the decision itself.
#[test]
fn the_numbers_in_force_are_the_registers_own_or_the_gateways() {
    let in_force = |min, max| {
        let codes = codes_in_force(&settings(), min, max);
        (codes.min, codes.batch, codes.batch_above_min())
    };
    assert_eq!(in_force(0, 0), (50, 500, true));
    assert_eq!(in_force(7, 0), (7, 500, true));
    assert_eq!(in_force(0, 51), (50, 51, true));
    assert_eq!(in_force(0, 50), (50, 50, false));
    assert_eq!(in_force(60, 90), (60, 90, true));
    assert_eq!(in_force(1999, 9000), (1999, BATCH_CAP, true));
    assert_eq!(in_force(BATCH_CAP, 9000), (BATCH_CAP, BATCH_CAP, false));
}

#[test]
fn a_batch_is_never_above_the_cap_and_never_at_or_below_the_minimum() {
    assert_eq!(BATCH_CAP, 2000);
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                register_max: 9000,
                ..low()
            }
        ),
        Decision::Request { size: 2000 }
    );
    // A batch equal to the minimum would be asked for again on every pass.
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                register_max: 50,
                ..low()
            }
        ),
        Decision::No(Why::BatchNotAboveThreshold)
    );
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                register_max: 51,
                ..low()
            }
        ),
        Decision::Request { size: 51 }
    );
}

/// The largest request brings `BATCH_CAP` less the dead codes: at the threshold or below it would
/// be made again on every pass; one above, it is made — for the batch, the service adds the rest.
#[test]
fn no_request_when_the_dead_codes_leave_even_the_largest_one_at_the_minimum() {
    let dead = |dead_codes, register_min| Facts {
        dead_codes,
        register_min,
        ..low()
    };
    let filled = Decision::No(Why::DeadCodesFillTheRequest);
    assert_eq!(
        decide(&settings(), &dead(BATCH_CAP - 51, 0)),
        Decision::Request { size: 500 }
    );
    assert_eq!(decide(&settings(), &dead(BATCH_CAP - 50, 0)), filled);
    assert_eq!(decide(&settings(), &dead(BATCH_CAP + 7, 0)), filled);
    // The register's own minimum is the threshold when it has one.
    assert_eq!(
        decide(&settings(), &dead(BATCH_CAP - 101, 100)),
        Decision::Request { size: 500 }
    );
    assert_eq!(decide(&settings(), &dead(BATCH_CAP - 100, 100)), filled);
    // Enough free codes: nothing is wanted, so nothing is wrong.
    assert_eq!(
        decide(
            &settings(),
            &Facts {
                free_codes: 51,
                ..dead(BATCH_CAP, 0)
            }
        ),
        Decision::No(Why::EnoughCodes)
    );
}

// ─── what a failure means (pure) ───────────────────────────────────────────

#[test]
fn an_answer_that_never_came_is_ambiguous_and_a_bad_previous_hash_is_a_fork() {
    assert_eq!(
        classify(&ReplenishError::DpsTransport("timeout".into())),
        Failure::Ambiguous
    );
    assert_eq!(
        classify(&ReplenishError::DpsServer {
            code: -12,
            message: "ERROR_BAD_HASH_PREV".into()
        }),
        Failure::ForkSuspected
    );
    assert_eq!(
        classify(&ReplenishError::DpsServer {
            code: -8,
            message: "no".into()
        }),
        Failure::Refused
    );
    assert_eq!(
        classify(&ReplenishError::DpsServer {
            code: 12,
            message: "not the code".into()
        }),
        Failure::Refused
    );
}

#[test]
fn a_failure_after_the_answer_is_a_fork_and_one_before_the_wire_is_not() {
    assert_eq!(
        classify(&ReplenishError::Internal(anyhow::anyhow!("persist failed"))),
        Failure::ForkSuspected
    );
    assert_eq!(
        classify(&ReplenishError::SeedUpdateMissing),
        Failure::ForkSuspected
    );
    assert_eq!(classify(&ReplenishError::NodeStateMissing), Failure::Local);
    assert_eq!(
        classify(&ReplenishError::Db(sqlx::Error::RowNotFound)),
        Failure::Local
    );
    assert_eq!(
        classify(&ReplenishError::UndrainedOfflineBacklog {
            fiscal_number: FN.into(),
            undrained: 2
        }),
        Failure::Skipped
    );
    assert_eq!(
        classify(&ReplenishError::FenceActive {
            fiscal_number: FN.into()
        }),
        Failure::Skipped
    );
}

#[test]
fn the_first_look_is_at_start_and_the_next_one_an_interval_later() {
    let start = Instant::now();
    let every = Duration::from_secs(300);
    let mut schedule = Schedule::starting(start);
    assert!(schedule.is_due(start), "due on the first tick");

    schedule.passed(start, every);
    assert!(!schedule.is_due(start));
    assert!(!schedule.is_due(start + Duration::from_secs(299)));
    assert!(
        schedule.is_due(start + every),
        "due exactly an interval later"
    );
    assert!(schedule.is_due(start + Duration::from_secs(301)));
}

// ─── against a database and a scripted tax service ─────────────────────────

async fn boot_app() -> (tempfile::TempDir, App) {
    boot_app_with("").await
}

/// As [`boot_app`], with more config appended.
async fn boot_app_with(extra: &str) -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir
        .path()
        .join("auto.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let toml_text = format!(
        r#"
app_name = "prro"
version  = "0.1.0"

[database]
db_path = "{db_path}"
secure_db_path = "{db_path}_secure"

[admin_ui]
enabled = false
listen  = "127.0.0.1:8443"
{extra}"#
    );
    let app = App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap();
    (dir, app)
}

/// A register ONLINE with an OPENED shift and no codes.
async fn seed_register(app: &App, min: i64, max: i64) {
    fn_repo::insert(
        app.db(),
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
            min_offline_codes: min,
            max_offline_codes: max,
        },
    )
    .await
    .unwrap();
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Opened, 1)
        .await
        .unwrap();
}

fn scripted() -> Arc<ScriptedDps> {
    Arc::new(ScriptedDps::new(
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ))
}

fn granted(first: usize, count: usize) -> Result<OfflineCodesResponse, DpsError> {
    Ok(OfflineCodesResponse {
        codes: (first..first + count)
            .map(|i| format!("code-{i}"))
            .collect(),
    })
}

struct Reach(bool);
#[async_trait]
impl DpsReachability for Reach {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.0
    }
}

/// One look at the register, the tax service reachable.
async fn look(app: &App, dps: &ScriptedDps, memory: &mut Memory, now: Instant) -> Outcome {
    tick_for_register(
        app,
        dps,
        &det_signing_ctx(),
        Some(&Reach(true)),
        &settings(),
        FN,
        memory,
        now,
    )
    .await
}

/// The automation's audit rows for the register, oldest first.
async fn rows(app: &App) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event_type FROM audit_log WHERE entity_type = ? AND entity_id = ? \
         ORDER BY audit_id",
    )
    .bind(AUDIT_ENTITY)
    .bind(FN)
    .fetch_all(app.db())
    .await
    .unwrap()
}

async fn free_codes(app: &App) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap()
}

async fn seed(app: &App) -> Option<[u8; 32]> {
    node_state::get(app.db(), FN)
        .await
        .unwrap()
        .unwrap()
        .last_known_unsigned_xml_sha256
}

/// A document of the register in the given state.
async fn document(app: &App, lnd: i64, state: &str) {
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical) \
         VALUES (?, ?, ?, ?, 'SELL', ?, 'b1', 't1', 'ONLINE', '2026-12-08T12:00:00Z', '{}', ?)",
    )
    .bind(&[lnd as u8; 16][..])
    .bind(&[lnd as u8 ^ 0xFF; 16][..])
    .bind(FN)
    .bind(lnd)
    .bind(state)
    .bind(&[0u8; 32][..])
    .execute(app.db())
    .await
    .expect("document");
}

fn transport_error() -> Result<OfflineCodesResponse, DpsError> {
    Err(DpsError::Transport("connection reset".into()))
}

#[tokio::test]
async fn a_register_without_codes_is_given_a_batch_and_the_chain_moves_once() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let dps = scripted();
    dps.push_ask_codes(granted(0, 60));
    let before = seed(&app).await;

    let outcome = look(&app, &dps, &mut Memory::default(), Instant::now()).await;

    assert_eq!(outcome, Outcome::Granted { inserted: 60 });
    assert_eq!(free_codes(&app).await, 60);
    assert_ne!(seed(&app).await, before, "the request moved the chain seed");
    assert_eq!(dps.calls().len(), 1);
    assert_eq!(rows(&app).await, vec![EVENT_ATTEMPT, EVENT_GRANTED]);
    assert!(!is_stopped(app.db(), FN).await.unwrap());
}

#[tokio::test]
async fn a_register_with_enough_codes_is_not_asked_for() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let dps = scripted();
    dps.push_ask_codes(granted(0, 60));
    let mut memory = Memory::default();
    let now = Instant::now();
    look(&app, &dps, &mut memory, now).await;

    // 60 free codes, the minimum is 50: nothing more is asked, and the register is not
    // resting either - it simply has enough.
    let again = look(&app, &dps, &mut memory, now + Duration::from_secs(1)).await;

    assert_eq!(again, Outcome::NotAsked(Why::EnoughCodes));
    assert_eq!(dps.calls().len(), 1, "one request in all");
    assert_eq!(rows(&app).await.len(), 2, "and no new row");
}

#[tokio::test]
async fn codes_that_a_sale_cannot_take_do_not_count_as_free() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    // A hundred rows without a code from the tax service: unused, but no sale can take them.
    for i in 0..100 {
        sqlx::query("INSERT INTO offline_codes(fiscal_number, code_lnd) VALUES (?, ?)")
            .bind(FN)
            .bind(i + 1)
            .execute(app.db())
            .await
            .unwrap();
    }
    let dps = scripted();
    dps.push_ask_codes(granted(0, 60));

    let outcome = look(&app, &dps, &mut Memory::default(), Instant::now()).await;

    assert_eq!(outcome, Outcome::Granted { inserted: 60 });
}

#[tokio::test]
async fn a_register_in_the_wrong_state_makes_no_call_and_leaves_no_row() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    sqlx::query("UPDATE node_state SET shift_state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    let dps = scripted();

    let outcome = look(&app, &dps, &mut Memory::default(), Instant::now()).await;

    assert_eq!(outcome, Outcome::NotAsked(Why::ShiftNotOpened));
    assert!(dps.calls().is_empty());
    assert!(rows(&app).await.is_empty());
}

#[tokio::test]
async fn a_tax_service_that_is_plainly_not_there_is_not_asked_and_nothing_stops() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let dps = scripted();

    let outcome = tick_for_register(
        &app,
        dps.as_ref(),
        &det_signing_ctx(),
        Some(&Reach(false)),
        &settings(),
        FN,
        &mut Memory::default(),
        Instant::now(),
    )
    .await;

    assert_eq!(outcome, Outcome::Unreachable);
    assert!(dps.calls().is_empty());
    assert!(rows(&app).await.is_empty(), "not even an attempt on record");
    assert!(!is_stopped(app.db(), FN).await.unwrap());
}

#[tokio::test]
async fn an_answer_that_never_came_stops_the_register_and_nothing_moves() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let dps = scripted();
    dps.push_ask_codes(transport_error());
    dps.push_ask_codes(granted(0, 60)); // must never be reached
    let before = seed(&app).await;
    let mut memory = Memory::default();
    let now = Instant::now();

    let outcome = look(&app, &dps, &mut memory, now).await;

    assert_eq!(outcome, Outcome::Failed(Failure::Ambiguous));
    assert_eq!(rows(&app).await, vec![EVENT_ATTEMPT, EVENT_AMBIGUOUS]);
    assert_eq!(seed(&app).await, before, "the automation moves no seed");
    assert_eq!(free_codes(&app).await, 0);
    let node = node_state::get(app.db(), FN).await.unwrap().unwrap();
    assert_eq!(node.mode, NodeMode::Online, "and no mode");
    // Not a stop (2026-12-21): the lost answer waits for the tax service to be asked.
    assert!(!is_stopped(app.db(), FN).await.unwrap());

    // Passes later - a day later - still nothing is sent: the question cannot be asked here,
    // so the register rests, or waits for the check.
    for later in [1, 3600, 86_400] {
        let again = look(&app, &dps, &mut memory, now + Duration::from_secs(later)).await;
        assert!(
            matches!(
                again,
                Outcome::Resting | Outcome::NotAsked(Why::PendingClear)
            ),
            "{later}: {again:?}"
        );
    }
    assert_eq!(dps.calls().len(), 1, "one request, never repeated");
    assert_eq!(rows(&app).await.len(), 2);
}

#[tokio::test]
async fn the_stop_survives_a_restart() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let dps = scripted();
    dps.push_ask_codes(transport_error());
    dps.push_ask_codes(granted(0, 60));
    look(&app, &dps, &mut Memory::default(), Instant::now()).await;

    // A restart: nothing the loop remembered is left — the lost answer is in the audit log.
    let after_restart = look(&app, &dps, &mut Memory::default(), Instant::now()).await;

    assert_eq!(after_restart, Outcome::NotAsked(Why::PendingClear));
    assert_eq!(dps.calls().len(), 1);
}

#[tokio::test]
async fn a_request_the_process_died_in_the_middle_of_is_a_stop_too() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    // Only the intent is on record: the process was gone before any outcome.
    prro::db::repositories::audit_log::append(
        app.db(),
        AUDIT_ENTITY,
        FN,
        EVENT_ATTEMPT,
        prro::db::models::enums::Severity::Info,
        None,
        Some(r#"{"accepted_lnd":null,"size":500,"free":0}"#),
    )
    .await
    .unwrap();
    let dps = scripted();
    dps.push_ask_codes(granted(0, 60));

    let outcome = look(&app, &dps, &mut Memory::default(), Instant::now()).await;

    assert_eq!(outcome, Outcome::NotAsked(Why::Stopped));
    assert!(dps.calls().is_empty());
    assert!(is_stopped(app.db(), FN).await.unwrap());
}

#[tokio::test]
async fn a_later_accepted_document_lifts_the_stop_and_an_earlier_one_does_not() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    document(&app, 7, "ACK").await; // accepted BEFORE the request
    let dps = scripted();
    dps.push_ask_codes(transport_error());
    dps.push_ask_codes(granted(0, 60));
    let mut memory = Memory::default();
    let now = Instant::now();
    assert_eq!(
        look(&app, &dps, &mut memory, now).await,
        Outcome::Failed(Failure::Ambiguous)
    );

    // Documents that prove nothing: an older number, and a newer one the tax service has
    // not accepted. (The lost answer is no longer a stop of the automation; it is an
    // outstanding ambiguity, lifted by the same proof.)
    document(&app, 5, "ACK").await;
    document(&app, 8, "SENDING").await;
    document(&app, 9, "REJECTED").await;
    let later = now + settings().backoff;
    assert_eq!(
        look(&app, &dps, &mut memory, later).await,
        Outcome::NotAsked(Why::PendingClear)
    );
    assert!(pending(&app).await);

    // A newer document accepted by the tax service: both sides agree on the tip again.
    sqlx::query("DELETE FROM fiscal_documents WHERE lnd = 8")
        .execute(app.db())
        .await
        .unwrap();
    document(&app, 10, "SENT").await;
    assert!(!pending(&app).await);

    let resumed = look(&app, &dps, &mut memory, later + settings().backoff).await;

    assert_eq!(resumed, Outcome::Granted { inserted: 60 });
    assert_eq!(
        rows(&app).await,
        vec![EVENT_ATTEMPT, EVENT_AMBIGUOUS, EVENT_ATTEMPT, EVENT_GRANTED]
    );
    assert_eq!(dps.calls().len(), 2);
    assert!(!is_stopped(app.db(), FN).await.unwrap());
}

/// The stop that stays a stop — a fork — is lifted by the same proof, and the lifting is on
/// record before the next request.
#[tokio::test]
async fn a_later_accepted_document_lifts_a_fork_stop() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    document(&app, 7, "ACK").await;
    let dps = scripted();
    dps.push_ask_codes(Err(DpsError::Server {
        code: -12,
        message: "ERROR_BAD_HASH_PREV  store aa chk bb".into(),
    }));
    dps.push_ask_codes(granted(0, 60));
    let mut memory = Memory::default();
    let now = Instant::now();
    assert_eq!(
        look(&app, &dps, &mut memory, now).await,
        Outcome::Failed(Failure::ForkSuspected)
    );
    document(&app, 5, "ACK").await;
    assert_eq!(
        look(&app, &dps, &mut memory, now).await,
        Outcome::NotAsked(Why::Stopped)
    );

    document(&app, 10, "SENT").await;
    assert_eq!(
        look(&app, &dps, &mut memory, now).await,
        Outcome::Granted { inserted: 60 }
    );
    assert_eq!(
        rows(&app).await,
        vec![
            EVENT_ATTEMPT,
            EVENT_FORK_SUSPECTED,
            EVENT_RESUMED,
            EVENT_ATTEMPT,
            EVENT_GRANTED
        ]
    );
}

/// Is a lost answer of the register still waiting for its check (the one reader)?
async fn pending(app: &App) -> bool {
    prro::services::offline_sync::offline_code_replenish::outstanding_ambiguity(app.db(), FN)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn each_accepted_state_lifts_a_stop() {
    for state in ["SENT", "KVT1", "KVT2", "ACK"] {
        let (_dir, app) = boot_app().await;
        seed_register(&app, 0, 0).await;
        let dps = scripted();
        dps.push_ask_codes(transport_error());
        look(&app, &dps, &mut Memory::default(), Instant::now()).await;
        assert!(pending(&app).await);

        document(&app, 3, state).await;

        assert!(!pending(&app).await, "{state}");
        assert!(!is_stopped(app.db(), FN).await.unwrap(), "{state}");
    }
}

#[tokio::test]
async fn a_bad_previous_hash_stops_the_register_without_touching_it() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let dps = scripted();
    dps.push_ask_codes(Err(DpsError::Server {
        code: -12,
        message: "ERROR_BAD_HASH_PREV  store aa chk bb".into(),
    }));
    let before = seed(&app).await;
    let mut memory = Memory::default();
    let now = Instant::now();

    let outcome = look(&app, &dps, &mut memory, now).await;

    assert_eq!(outcome, Outcome::Failed(Failure::ForkSuspected));
    assert_eq!(rows(&app).await, vec![EVENT_ATTEMPT, EVENT_FORK_SUSPECTED]);
    assert_eq!(seed(&app).await, before);
    let node = node_state::get(app.db(), FN).await.unwrap().unwrap();
    assert_eq!(
        (node.mode, node.shift_state),
        (NodeMode::Online, ShiftState::Opened),
        "repair is the held-document path's, not this one's"
    );
    assert_eq!(
        look(&app, &dps, &mut memory, now + Duration::from_secs(7200)).await,
        Outcome::NotAsked(Why::Stopped)
    );
}

#[tokio::test]
async fn a_refusal_rests_the_register_for_the_backoff_and_does_not_stop_it() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let dps = scripted();
    dps.push_ask_codes(Err(DpsError::Server {
        code: -8,
        message: "not now".into(),
    }));
    dps.push_ask_codes(granted(0, 60));
    let mut memory = Memory::default();
    let now = Instant::now();
    let backoff = settings().backoff;

    assert_eq!(
        look(&app, &dps, &mut memory, now).await,
        Outcome::Failed(Failure::Refused)
    );
    assert_eq!(rows(&app).await, vec![EVENT_ATTEMPT, EVENT_REFUSED]);
    assert!(!is_stopped(app.db(), FN).await.unwrap());

    assert_eq!(
        look(
            &app,
            &dps,
            &mut memory,
            now + backoff - Duration::from_secs(1)
        )
        .await,
        Outcome::Resting
    );
    assert_eq!(dps.calls().len(), 1);
    // Exactly when the backoff ends the register is looked at again.
    assert_eq!(
        look(&app, &dps, &mut memory, now + backoff).await,
        Outcome::Granted { inserted: 60 }
    );
}

#[tokio::test]
async fn a_grant_that_leaves_the_register_short_is_not_followed_by_another_at_once() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let dps = scripted();
    dps.push_ask_codes(granted(0, 3)); // asked for 500, given 3
    dps.push_ask_codes(granted(3, 60));
    let mut memory = Memory::default();
    let now = Instant::now();

    assert_eq!(
        look(&app, &dps, &mut memory, now).await,
        Outcome::Granted { inserted: 3 }
    );
    assert_eq!(
        look(&app, &dps, &mut memory, now + Duration::from_secs(300)).await,
        Outcome::Resting,
        "still short: asking again at once would only move the chain"
    );
    assert_eq!(dps.calls().len(), 1);
    assert_eq!(
        look(&app, &dps, &mut memory, now + settings().backoff).await,
        Outcome::Granted { inserted: 60 }
    );
}

#[tokio::test]
async fn a_register_that_cannot_be_read_is_skipped_without_a_call() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    let dps = scripted();

    let outcome = look(&app, &dps, &mut Memory::default(), Instant::now()).await;

    assert_eq!(outcome, Outcome::NotReady);
    assert!(dps.calls().is_empty());
    assert!(rows(&app).await.is_empty());
}

#[tokio::test]
async fn the_status_says_when_the_automation_is_stopped() {
    let (_dir, app) = boot_app().await;
    seed_register(&app, 0, 0).await;
    let healthy = register_health::counters(app.db(), &SystemClock, FN)
        .await
        .unwrap();
    assert!(!healthy.auto_replenish_stopped);

    // A fork stops the automation (a lost answer no longer does — it waits for its check:
    // `tests/codes_answer_cleared.rs`).
    let dps = scripted();
    dps.push_ask_codes(Err(DpsError::Server {
        code: -12,
        message: "ERROR_BAD_HASH_PREV  store aa chk bb".into(),
    }));
    look(&app, &dps, &mut Memory::default(), Instant::now()).await;

    let counters = register_health::counters(app.db(), &SystemClock, FN)
        .await
        .unwrap();
    assert!(counters.auto_replenish_stopped);
    let reasons =
        register_health::attention(NodeMode::Online, ShiftState::Opened, true, false, &counters);
    assert!(reasons.contains(&"AUTO_REPLENISH_STOPPED"), "{reasons:?}");
    // … and a healthy register does not carry the reason.
    let calm = register_health::attention(
        NodeMode::Online,
        ShiftState::Opened,
        true,
        false,
        &register_health::Counters {
            auto_replenish_stopped: false,
            ..counters
        },
    );
    assert!(!calm.contains(&"AUTO_REPLENISH_STOPPED"), "{calm:?}");
}

#[test]
fn the_feature_is_off_unless_the_config_turns_it_on_and_its_numbers_are_bounded() {
    let base = "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"a.db\"\nsecure_db_path = \"b.db\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n";
    let default = AppConfig::from_toml(base).unwrap().offline.auto_replenish();
    // On since 2026-12-27, when the file does not name it; `false` turns it off.
    assert!(default.enabled);
    let off = AppConfig::from_toml(&format!(
        "{base}\n[offline]\nauto_replenish_codes = false\n"
    ));
    assert!(!off.unwrap().offline.auto_replenish().enabled);
    assert_eq!((default.min_free, default.batch), (50, 500));
    assert_eq!(default.check_every, Duration::from_secs(300));
    assert_eq!(default.backoff, Duration::from_secs(3600));

    let wild = format!(
        "{base}\n[offline]\nauto_replenish_codes = true\nauto_replenish_min_free = 0\n\
         auto_replenish_batch = 999999\nauto_replenish_check_interval_seconds = 1\n\
         auto_replenish_backoff_seconds = 1\n"
    );
    let bounded = AppConfig::from_toml(&wild)
        .unwrap()
        .offline
        .auto_replenish();
    assert!(bounded.enabled);
    assert_eq!((bounded.min_free, bounded.batch), (1, 2000));
    assert_eq!(bounded.check_every, Duration::from_secs(60));
    assert_eq!(bounded.backoff, Duration::from_secs(300));

    let high = format!(
        "{base}\n[offline]\nauto_replenish_min_free = 5000\n\
         auto_replenish_check_interval_seconds = 999999\nauto_replenish_backoff_seconds = 9999999\n"
    );
    let capped = AppConfig::from_toml(&high)
        .unwrap()
        .offline
        .auto_replenish();
    assert_eq!(capped.min_free, 2000);
    assert_eq!(capped.check_every, Duration::from_secs(3600));
    assert_eq!(capped.backoff, Duration::from_secs(86_400));
}

// ─── the pass over all registers, as the service's loop makes it ───────────

mod pass {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    use prro::db::repositories::operators as ops_repo;
    use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
    use prro::runtime::coding::Coding;
    use prro::runtime::supervisor::auto_replenish_all;
    use prro::services::write_path::stage_sign::SigningContext;
    use prro::transports::dps::channel::DpsChannel;
    use prro::transports::dps::dto::{
        CheckAck, CheckEnvelope, CheckSignBlob, RroInfo, StatusSnapshot,
    };
    use prro::transports::dps::RawSendObservation;

    struct TestKeys;
    #[async_trait]
    impl OperatorKeyLoader for TestKeys {
        async fn load(
            &self,
            operator_id: &str,
            _key_path: &Path,
            _password: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            Ok(common::det_signing_ctx_for(operator_id))
        }
    }

    /// A key with a certificate: without one the return probe cannot sign its question, and
    /// asks nothing.
    struct SigningKeys;
    #[async_trait]
    impl OperatorKeyLoader for SigningKeys {
        async fn load(
            &self,
            operator_id: &str,
            _key_path: &Path,
            _password: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            let mut ctx = common::det_signing_ctx_for(operator_id);
            ctx.session = prro::crypto::session::SigningSession::new_for_test(
                operator_id.to_string(),
                [7u8; 32],
                include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer").to_vec(),
            );
            Ok(ctx)
        }
    }

    /// A tax service that says it is there, counts how often it was asked, and answers nothing
    /// else.
    struct SaysItIsThere(AtomicUsize);

    fn nothing_else<T>() -> Result<T, DpsError> {
        Err(DpsError::Transport("only statusRro is answered".into()))
    }

    #[async_trait]
    impl DpsChannel for SaysItIsThere {
        async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
            unreachable!("nothing is waiting to be sent")
        }
        async fn send_chk_observed(
            &self,
            _: CheckEnvelope,
        ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
            unreachable!("nothing is waiting to be sent")
        }
        async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
            nothing_else()
        }
        async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
            nothing_else()
        }
        async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(StatusSnapshot {
                open_shift: true,
                online: true,
                last_signer: "Cashier".into(),
            })
        }
        async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
            nothing_else()
        }
        async fn ask_offline_codes(
            &self,
            _: CheckEnvelope,
        ) -> Result<OfflineCodesResponse, DpsError> {
            nothing_else()
        }
    }

    /// The register with one operator whose key is loaded, over the given tax service.
    async fn registry_over(app: &App, dps: Arc<dyn DpsChannel>) -> BindingsRegistry {
        registry_with(app, dps, &TestKeys).await
    }

    async fn registry_with(
        app: &App,
        dps: Arc<dyn DpsChannel>,
        keys: &dyn OperatorKeyLoader,
    ) -> BindingsRegistry {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: "3000000001".into(),
                fiscal_number: FN.into(),
                name: "cashier".into(),
                key_path: "/nowhere/key.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").expect("encode"),
            },
        )
        .await
        .expect("operator");
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, keys)
            .await
            .expect("registry")
    }

    #[tokio::test]
    async fn the_pass_asks_for_every_register_with_a_key_and_skips_the_rest() {
        let (_dir, app) = boot_app().await;
        seed_register(&app, 0, 0).await;
        let dps = scripted();
        dps.push_ask_codes(granted(0, 60));
        let registry = registry_over(&app, dps.clone()).await;
        let (_stop, not_stopped) = tokio::sync::watch::channel(false);

        auto_replenish_all(
            &app,
            &registry,
            // A register nobody loaded a key for is passed over, not an error.
            &["4999999999".to_string(), FN.to_string()],
            &not_stopped,
            Some(&Reach(true)),
            &settings(),
            &mut Memory::default(),
        )
        .await;

        assert_eq!(free_codes(&app).await, 60);
        assert_eq!(rows(&app).await, vec![EVENT_ATTEMPT, EVENT_GRANTED]);
    }

    #[tokio::test]
    async fn the_services_own_loop_walks_the_registers_of_its_registry() {
        // The whole service, as `prro serve` runs it over a registry: its probe loop looks
        // at the registers of that registry on its first tick. (Before this test nothing
        // noticed a service whose loops walked no register at all.)
        let (_dir, app) = boot_app_with("\n[offline]\nauto_replenish_codes = true\n").await;
        seed_register(&app, 0, 0).await;
        let dps = scripted();
        dps.push_ask_codes(granted(0, 60));
        let registry = registry_over(&app, dps.clone()).await;
        let pool = app.db().clone();
        // Run until the codes are there - or for twenty seconds at most.
        let codes_arrived = async move {
            for _ in 0..400 {
                let free: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ?",
                )
                .bind(FN)
                .fetch_one(&pool)
                .await
                .unwrap();
                if free > 0 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };

        prro::runtime::supervisor::run_with_registry(
            app.clone(),
            Arc::new(registry),
            codes_arrived,
        )
        .await
        .expect("the service runs and stops");

        assert_eq!(free_codes(&app).await, 60);
        assert_eq!(rows(&app).await, vec![EVENT_ATTEMPT, EVENT_GRANTED]);
    }

    #[tokio::test]
    async fn the_services_own_loop_asks_about_a_register_that_is_offline() {
        // The same loop's other errand, over the whole service: a register offline without a
        // term comes back by itself once the tax service answers.
        let (_dir, app) = boot_app().await;
        seed_register(&app, 0, 0).await;
        prro::admin::go_offline(app.db(), FN, "drill")
            .await
            .expect("offline");
        let dps = Arc::new(SaysItIsThere(AtomicUsize::new(0)));
        let registry = registry_with(&app, dps.clone(), &SigningKeys).await;
        let pool = app.db().clone();
        // Run until the register has left OFFLINE - or for twenty seconds at most.
        let came_back = async move {
            for _ in 0..400 {
                let node = node_state::get(&pool, FN).await.unwrap().unwrap();
                if node.mode != NodeMode::Offline {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };

        prro::runtime::supervisor::run_with_registry(app.clone(), Arc::new(registry), came_back)
            .await
            .expect("the service runs and stops");

        assert_eq!(
            dps.0.load(Ordering::SeqCst),
            1,
            "asked once: the answer brought it back"
        );
        let node = node_state::get(app.db(), FN).await.unwrap().unwrap();
        assert!(
            matches!(node.mode, NodeMode::GoingOnline | NodeMode::Online),
            "{:?}",
            node.mode
        );
    }

    #[tokio::test]
    async fn a_pass_during_shutdown_asks_for_nothing() {
        let (_dir, app) = boot_app().await;
        seed_register(&app, 0, 0).await;
        let dps = scripted();
        dps.push_ask_codes(granted(0, 60));
        let registry = registry_over(&app, dps.clone()).await;
        let (_stop, stopping) = tokio::sync::watch::channel(true);

        auto_replenish_all(
            &app,
            &registry,
            &[FN.to_string()],
            &stopping,
            Some(&Reach(true)),
            &settings(),
            &mut Memory::default(),
        )
        .await;

        assert!(dps.calls().is_empty());
        assert!(rows(&app).await.is_empty());
    }
}

// ─── the connection check follows the register's own address ───────────────

mod own_address {
    use super::*;
    use std::path::Path;

    use prro::db::repositories::operators as ops_repo;
    use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
    use prro::runtime::coding::Coding;
    use prro::runtime::supervisor::auto_replenish_all;
    use prro::services::write_path::stage_sign::SigningContext;

    struct TestKeys;
    #[async_trait]
    impl OperatorKeyLoader for TestKeys {
        async fn load(
            &self,
            operator_id: &str,
            _key_path: &Path,
            _password: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            Ok(common::det_signing_ctx_for(operator_id))
        }
    }

    async fn registry_over(app: &App, dps: Arc<ScriptedDps>) -> BindingsRegistry {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: "3000000001".into(),
                fiscal_number: FN.into(),
                name: "cashier".into(),
                key_path: "/nowhere/key.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").expect("encode"),
            },
        )
        .await
        .expect("operator");
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &TestKeys)
            .await
            .expect("registry")
    }

    /// A local port nothing listens on — for the rest of this test process. Held by a socket
    /// bound with `SO_REUSEADDR` and never listening (a released port could be taken by another
    /// test that listens, and the "dead" address would answer): a connect to it is refused, and
    /// the kernel hands it to no other port-0 bind.
    async fn closed_port() -> std::net::SocketAddr {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(true).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        // Held, never listening, until the test process exits.
        std::mem::forget(socket);
        addr
    }

    /// One pass with NO injected check: the real one, to the register's recorded address.
    async fn pass(app: &App, registry: &BindingsRegistry) {
        let (_stop, not_stopped) = tokio::sync::watch::channel(false);
        auto_replenish_all(
            app,
            registry,
            &[FN.to_string()],
            &not_stopped,
            None,
            &settings(),
            &mut Memory::default(),
        )
        .await;
    }

    #[tokio::test]
    async fn a_register_whose_own_address_does_not_answer_is_not_asked_for() {
        let (_dir, app) = boot_app().await;
        seed_register(&app, 0, 0).await;
        let dps = scripted();
        dps.push_ask_codes(granted(0, 60));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let alive = listener.local_addr().unwrap();
        let dead = closed_port().await;
        // The main address answers; this register is routed to one that does not.
        let registry = registry_over(&app, dps.clone())
            .await
            .with_main_endpoint(&format!("http://{alive}"))
            .with_route_for(&[FN.to_string()], dps.clone(), &format!("http://{dead}"));

        pass(&app, &registry).await;

        assert!(dps.calls().is_empty());
        assert!(rows(&app).await.is_empty());
        drop(listener);
    }

    #[tokio::test]
    async fn a_register_whose_own_address_answers_is_asked_for() {
        let (_dir, app) = boot_app().await;
        seed_register(&app, 0, 0).await;
        let dps = scripted();
        dps.push_ask_codes(granted(0, 60));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let alive = listener.local_addr().unwrap();
        let dead = closed_port().await;
        // The main address is dead; this register's own one answers.
        let registry = registry_over(&app, dps.clone())
            .await
            .with_main_endpoint(&format!("http://{dead}"))
            .with_route_for(&[FN.to_string()], dps.clone(), &format!("http://{alive}"));

        pass(&app, &registry).await;

        assert_eq!(free_codes(&app).await, 60);
        assert_eq!(rows(&app).await, vec![EVENT_ATTEMPT, EVENT_GRANTED]);
        drop(listener);
    }
}
