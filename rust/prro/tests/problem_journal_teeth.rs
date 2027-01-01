//! Teeth for the problem journal (`problems`): what is recorded as a problem, when, as which
//! class and with which count — each pinned through the journal's real entry points
//! (`Journal::tick`, `note_start`, `store`, `report`, `tally`) over a real temp SQLite, on the
//! journal's clock seam (`services::time_budget::Clock`). No real minutes pass.
//!
//! The PC's own readings (memory, free disk space, file sizes) have no seam but one: the tests
//! that need them drive the real process (touched ballast memory), a volume with nothing free
//! (`/proc`, Linux only) and sparse files. The memory reading alone can be set
//! (`Journal::with_memory_reading`, `test-support`): the growth rule is played over days of a
//! memory that warms up, grows and restarts.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDateTime, TimeZone, Utc};
use prro::config::{AppConfig, ProblemsCfg};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Severity, ShiftState};
use prro::db::models::ids::DocumentId;
use prro::db::repositories::delivery_reservation::{self, NewReservation};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::operators::{self, NewOperator};
use prro::db::repositories::{audit_log, node_state};
use prro::db::tx::with_immediate;
use prro::problems as p;
use prro::problems::decisions::{self, is_decided, Decision, Rule, AUDIT, REFUSALS};
use prro::problems::journal::{self, Extra, Journal, Thresholds, TickSummary};
use prro::problems::store::{self, Occurrence, ProblemRow};
use prro::problems::{classify, explain, report, tally, ProblemClass, Source};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::services::time_budget::Clock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use sqlx::SqlitePool;

const FN: &str = "4000000001";
const FN2: &str = "4000000002";
const GIB: u64 = 1 << 30;

// ── the stand ────────────────────────────────────────────────────────────────────────────────

struct TestClock(AtomicI64);

impl Clock for TestClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc.timestamp_opt(self.0.load(Ordering::SeqCst), 0).unwrap()
    }
}

impl TestClock {
    fn at(t: DateTime<Utc>) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(t.timestamp())))
    }
    fn advance(&self, d: Duration) {
        self.0.fetch_add(d.num_seconds(), Ordering::SeqCst);
    }
}

struct Db {
    dir: tempfile::TempDir,
    main: SqlitePool,
}

async fn register(pool: &SqlitePool, fiscal_number: &str) {
    fn_repo::insert(
        pool,
        &NewFnConfig {
            fiscal_number: fiscal_number.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Prod,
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
}

async fn db() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let main = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .unwrap();
    register(&main, FN).await;
    Db { dir, main }
}

fn thresholds() -> Thresholds {
    Thresholds::from_cfg(&ProblemsCfg::default())
}

async fn rows(pool: &SqlitePool) -> Vec<ProblemRow> {
    store::list(pool, None).await.unwrap()
}

fn of_kind<'a>(rows: &'a [ProblemRow], kind: &str) -> Vec<&'a ProblemRow> {
    rows.iter().filter(|r| r.kind == kind).collect()
}

async fn warn(pool: &SqlitePool, event: &str) {
    audit_log::append(pool, "fn", FN, event, Severity::Warning, None, None)
        .await
        .unwrap();
}

async fn warn_at(pool: &SqlitePool, event: &str, created_at: &str) {
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, created_at) \
         VALUES ('fn', ?, ?, 'WARNING', ?)",
    )
    .bind(FN)
    .bind(event)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

async fn woken(n: &tokio::sync::Notify) -> bool {
    tokio::time::timeout(StdDuration::from_millis(100), n.notified())
        .await
        .is_ok()
}

/// The PC's readings switched off: no memory, disk or size limit can be crossed.
fn quiet_extra(dir: &Path) -> Extra {
    Extra {
        crashes_dir: dir.join("crashes"),
        companions_dir: dir.join("companions"),
        db_path: dir.join("main.db"),
        memory_limit_bytes: u64::MAX,
        memory_growth_percent: u64::MAX,
        disk_free_min_bytes: 0,
        db_max_bytes: u64::MAX,
    }
}

fn config(dir: &Path, db_path: &Path, problems: &str) -> AppConfig {
    AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
         [problems]\n{problems}\n",
        db_path.display().to_string().replace('\\', "/"),
        dir.join("secure.db")
            .display()
            .to_string()
            .replace('\\', "/"),
    ))
    .unwrap()
}

// ── the class table and the explanations ─────────────────────────────────────────────────────

/// The class is the technician's first signal: who has to act.
#[test]
fn each_known_code_gets_its_class() {
    use ProblemClass::{
        Environment as Env, KnownDifference as Known, OperatorAction as Op, OurDefect as Ours,
        TaxService as Tax,
    };
    let table: &[(Source, &str, &str, ProblemClass)] = &[
        (Source::Audit, "KVT2_CONFIRM_HOLD", "", Tax),
        (Source::Audit, "KVT2_CONFIRM_PROLONGED_HOLD", "", Tax),
        (Source::Audit, "INLINE_CONFIRM_EMPTY_ANSWER", "", Tax),
        (Source::Audit, "OFFLINE_CODES_REQUEST_NOT_SENT", "", Env),
        (Source::Audit, "SUPERVISOR_ENVIRONMENT_MISMATCH", "", Op),
        (Source::Audit, "REGISTRY_RELOAD_KEPT_OLD_BINDING", "", Op),
        (Source::Audit, "ADMIN_UI_LOGIN_FAILED", "", Op),
        (Source::Audit, "SHIFT_FORCE_SEAM_REFUSED", "", Op),
        (Source::Audit, "OPERATOR_ORPHAN_FN", "", Op),
        (Source::Audit, "BACKUP_ON_SAME_DEVICE", "", Op),
        (Source::Audit, "SOMETHING_UNHEARD_OF", "", Ours),
        (
            Source::Dps,
            "STAGE_SEND_TRANSIENT_RETRY",
            "RETRYABLE_TRANSPORT",
            Env,
        ),
        (Source::Dps, "STAGE_SEND_TRANSIENT_RETRY", "-5", Tax),
        (Source::Dps, "STAGE_SEND_NODE_BLOCKED", "", Op),
        (Source::Dps, "STAGE_SEND_OPERATOR_ESCALATION", "", Op),
        (Source::Dps, "STAGE_SEND_FN_NOT_REGISTERED", "", Op),
        (Source::Dps, "STAGE_SEND_REJECTED", "-3", Tax),
        (Source::Dps, "STAGE_SEND_REJECTED", "-6", Op),
        (Source::Dps, "STAGE_SEND_REJECTED", "-11", Op),
        (Source::Dps, "STAGE_SEND_REJECTED", "-13", Op),
        (Source::Dps, "STAGE_SEND_REJECTED", "-14", Op),
        (Source::Dps, "STAGE_SEND_REJECTED", "-5", Ours),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "NO_OPEN_SHIFT",
            Op,
        ),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "SHIFT_ALREADY_OPEN",
            Op,
        ),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "EXCISE_SALE_NOT_ALLOWED",
            Op,
        ),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "NODE_STOP_MODE",
            Op,
        ),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "FISCAL_REJECTED",
            Tax,
        ),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "EMPTY_GOODS",
            Known,
        ),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "IDEMPOTENCY_CONFLICT",
            Known,
        ),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "RETURN_CHECK_NUMBER_INVALID",
            Known,
        ),
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "WHAT_IS_THIS",
            Ours,
        ),
        (Source::Watchdog, p::KIND_NODE_MODE_STUCK, "STOP_MODE", Op),
        (
            Source::Watchdog,
            p::KIND_NODE_MODE_STUCK,
            "CRYPTO_DEGRADED",
            Env,
        ),
        (
            Source::Watchdog,
            p::KIND_NODE_MODE_STUCK,
            "GOING_OFFLINE",
            Ours,
        ),
        (Source::Watchdog, p::KIND_HELD_DOCUMENT, "", Op),
        (Source::Watchdog, p::KIND_PC_CLOCK_UNVERIFIED, "", Env),
        (Source::Watchdog, p::KIND_DOC_STUCK, "SENDING", Ours),
        (
            Source::Log,
            p::KIND_LOG_WARN,
            "prro/src/transports/dps/grpc.rs:120",
            Env,
        ),
        (
            Source::Log,
            p::KIND_LOG_WARN,
            "prro/src/runtime/clock_check.rs:5",
            Env,
        ),
        (
            Source::Log,
            p::KIND_LOG_WARN,
            "prro/src/services/write_path/inline.rs:9",
            Ours,
        ),
        (
            Source::Log,
            p::KIND_LOG_ERROR,
            "prro/src/transports/dps/grpc.rs:120",
            Ours,
        ),
        (
            Source::Companion,
            p::KIND_COMPANION_STALE,
            "WEBCHECK_MIRROR",
            Env,
        ),
        (Source::Companion, p::KIND_COMPANION_MALFORMED, "X", Ours),
        (Source::Resource, p::KIND_DISK_LOW, "", Env),
        (Source::Resource, p::KIND_MEMORY_HIGH, "", Ours),
        (Source::Resource, p::KIND_DB_LARGE, "", Ours),
        (Source::Process, p::KIND_UNCLEAN_STOP, "", Env),
        (Source::Process, p::KIND_FAILED_STOP, "", Ours),
    ];
    let wrong: Vec<String> = table
        .iter()
        .filter_map(|(source, kind, code, want)| {
            let got = classify(*source, kind, code);
            (got != *want)
                .then(|| format!("{source:?} / {kind} / {code:?}: {got:?}, want {want:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "wrong classes:\n{}", wrong.join("\n"));
}

/// The tax service's late answers are the tax service's, whoever met them: the start's guard or
/// the question about a document that has waited long enough to be shown.
#[test]
fn a_late_answer_is_the_tax_services_problem() {
    for kind in [
        "SENT_DOCUMENT_WAITS_ANSWER_BEHIND",
        "TIP_GUARD_DEFERRED_ANSWER_BEHIND",
    ] {
        assert_eq!(
            classify(Source::Audit, kind, ""),
            ProblemClass::TaxService,
            "{kind}"
        );
    }
}

/// The tax service's latest check is a document of ours a person ruled out, or has yet to rule on:
/// the person's matter. The question refused with a definite code: the tax service's.
#[test]
fn a_ruled_out_an_undecided_and_a_refused_question_are_not_our_defects() {
    for (kind, class) in [
        (
            "TIP_GUARD_DEFERRED_UNDECIDED_DOCUMENT",
            ProblemClass::OperatorAction,
        ),
        (
            "TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT",
            ProblemClass::OperatorAction,
        ),
        ("TAX_SERVICE_REFUSED_QUESTION", ProblemClass::TaxService),
    ] {
        assert_eq!(classify(Source::Audit, kind, ""), class, "{kind}");
    }
}

/// The explanation is chosen by where a problem was seen and what it is: each known pair
/// carries the sentence that tells the technician what happened.
#[test]
fn each_known_problem_gets_its_own_explanation() {
    let table: &[(Source, &str, &str, &str)] = &[
        (
            Source::Refusal,
            p::KIND_INGRESS_REFUSED,
            "NO_OPEN_SHIFT",
            "Шлюз відмовив касовій програмі",
        ),
        (
            Source::Dps,
            "STAGE_SEND_TRANSIENT_RETRY",
            "",
            "шлюз повторить сам",
        ),
        (
            Source::Dps,
            "STAGE_SEND_REJECTED",
            "-5",
            "Ймовірна вада побудови",
        ),
        (
            Source::Dps,
            "STAGE_SEND_FN_NOT_REGISTERED",
            "",
            "не зареєстровані",
        ),
        (Source::Dps, "STAGE_SEND_NODE_BLOCKED", "", "168 год"),
        (
            Source::Dps,
            "STAGE_SEND_OPERATOR_ESCALATION",
            "",
            "закрити попередню зміну",
        ),
        (
            Source::Dps,
            "STAGE_SEND_SOMETHING_NEW",
            "-7",
            "Податкова відповіла на документ помилкою",
        ),
        (
            Source::Watchdog,
            p::KIND_DOC_STUCK,
            "SENDING",
            "Документ надто довго",
        ),
        (
            Source::Watchdog,
            p::KIND_NODE_MODE_STUCK,
            "STOP_MODE",
            "Каса надто довго",
        ),
        (
            Source::Watchdog,
            p::KIND_HELD_DOCUMENT,
            "",
            "утримано до рішення оператора",
        ),
        (
            Source::Watchdog,
            p::KIND_PC_CLOCK_UNVERIFIED,
            "",
            "не вдається звірити",
        ),
        (
            Source::Ledger,
            p::KIND_LEDGER_INVARIANT,
            "STUCK_SENDING",
            "Перевірка журналу документів",
        ),
        (Source::Process, p::KIND_UNCLEAN_STOP, "", "не штатно"),
        (
            Source::Process,
            p::KIND_FAILED_STOP,
            "",
            "власних фонових задач",
        ),
        (Source::Audit, "PC_CLOCK_SKEWED", "", "синхронізацію часу"),
        (
            Source::Audit,
            "SUPERVISOR_LOOP_DIED",
            "",
            "аварійно завершилась",
        ),
        (
            Source::Audit,
            "OPERATOR_KEY_LOAD_FAILED",
            "",
            "Ключ касира не вдалося відкрити",
        ),
        (
            Source::Audit,
            "RETURN_ONLINE_PROBE_FAILED",
            "",
            "Податкова недоступна",
        ),
        (
            Source::Audit,
            "SUPERVISOR_DPS_UNREACHABLE_AT_BOOT",
            "",
            "Податкова недоступна",
        ),
        (
            Source::Audit,
            "ADMIN_UI_LOGIN_FAILED",
            "",
            "неправильний PIN",
        ),
        (
            Source::Audit,
            "BACKUP_ON_SAME_DEVICE",
            "",
            "теку на іншому диску (налаштування [backup] dir)",
        ),
        // Without a sentence of its own: by its class.
        (Source::Audit, "SOMETHING_UNHEARD_OF", "", "можлива вада"),
        (
            Source::Audit,
            "SHIFT_RELEASE_REFUSED",
            "",
            "Зупинену зміну не звільнено",
        ),
    ];
    let wrong: Vec<String> = table
        .iter()
        .filter_map(|(source, kind, code, phrase)| {
            let got = explain(*source, kind, code);
            (!got.contains(phrase))
                .then(|| format!("{source:?} / {kind}: {got:?} lacks {phrase:?}"))
        })
        .collect();
    assert!(
        wrong.is_empty(),
        "wrong explanations:\n{}",
        wrong.join("\n")
    );
}

/// The tax service's answer decides what the technician reads: which of the two it does not know —
/// the register or the cashier's key — and that the outcome of a send is not known yet.
#[test]
fn a_problem_of_a_send_says_what_its_answer_tells() {
    for (kind, code, phrase) in [
        (
            "STAGE_SEND_FN_NOT_REGISTERED",
            "-13",
            "касу не зареєстровано",
        ),
        (
            "STAGE_SEND_FN_NOT_REGISTERED",
            "-14",
            "ключ касира не зареєстровано",
        ),
        ("STAGE_SEND_PROBE_REQUIRED", "", "з її відповіді не видно"),
    ] {
        let text = explain(Source::Dps, kind, code);
        assert!(text.contains(phrase), "{kind} / {code:?}: {text:?}");
    }
}

/// An audit kind is explained by its own sentence; one without it, or in a case the sentence is not
/// about, by what was decided about it: nothing to do, or possibly our defect.
#[test]
fn an_audit_kind_is_explained_by_its_own_sentence_or_else_by_its_decision() {
    for entry in AUDIT {
        let phrase = match entry.rule {
            Rule::Always(_) if !entry.says.is_empty() => entry.says,
            Rule::Always(Decision::NotAProblem) => "це не проблема, нічого робити не треба",
            Rule::Always(Decision::Ours | Decision::Undecided)
            | Rule::ForCode {
                otherwise: Decision::Ours | Decision::Undecided,
                ..
            } => "можлива вада, повідомте розробника",
            _ => continue,
        };
        let text = explain(Source::Audit, entry.kind, "ANY_CODE");
        assert!(text.contains(phrase), "{}: {text:?}", entry.kind);
    }
}

/// The class headings of the admin page and `prro admin problems`: every class has its own
/// title, and each title says which class it is.
#[test]
fn each_class_has_its_own_title() {
    let table = [
        (ProblemClass::OurDefect, "вада"),
        (ProblemClass::TaxService, "Податкова"),
        (ProblemClass::Environment, "Середовище"),
        (ProblemClass::OperatorAction, "оператора"),
        (ProblemClass::KnownDifference, "Відома відмінність"),
    ];
    assert_eq!(
        table.len(),
        ProblemClass::ALL.len(),
        "every class is in the table"
    );
    for (class, word) in table {
        let title = class.title_uk();
        assert!(!title.is_empty(), "{class:?} has a title");
        assert!(title.contains(word), "{class:?}: {title:?} lacks {word:?}");
    }
    let titles: std::collections::BTreeSet<&str> =
        ProblemClass::ALL.iter().map(|c| c.title_uk()).collect();
    assert_eq!(
        titles.len(),
        ProblemClass::ALL.len(),
        "the titles are distinct"
    );
}

/// The journal names a register by its fiscal number, and the gateway as a whole «шлюз».
#[test]
fn a_row_names_its_register_or_the_gateway() {
    assert_eq!(report::register_word(""), "шлюз");
    assert_eq!(report::register_word(FN), FN);
}

// ── the table of decisions ───────────────────────────────────────────────────────────────────

/// The words of a list.
fn set(words: &str) -> BTreeSet<&str> {
    words.split_whitespace().collect()
}

/// What each decision becomes in the journal.
fn class_of(decision: Decision) -> ProblemClass {
    match decision {
        Decision::Environment => ProblemClass::Environment,
        Decision::TaxService => ProblemClass::TaxService,
        Decision::OperatorAction => ProblemClass::OperatorAction,
        Decision::KnownDifference => ProblemClass::KnownDifference,
        Decision::Ours | Decision::Undecided | Decision::NotAProblem => ProblemClass::OurDefect,
    }
}

/// Every entry of the audit table is a token the journal can read, stands once, gets its
/// decision's class, and — when the class is not ours — says what happened in words of its own.
#[test]
fn every_decided_kind_gets_its_decisions_class_and_its_own_sentence() {
    let mut seen = BTreeSet::new();
    let mut wrong = Vec::new();
    for entry in AUDIT {
        let kind = entry.kind;
        assert!(p::safe_kind(kind).is_some(), "{kind} is no kind token");
        assert!(seen.insert(kind), "{kind} stands twice");
        assert!(is_decided(kind), "{kind}");
        let cases = match entry.rule {
            Rule::Always(decision) => vec![("", decision), ("ANY_CODE", decision)],
            Rule::ForCode {
                codes,
                then,
                otherwise,
            } => {
                let mut cases: Vec<_> = codes.iter().map(|code| (*code, then)).collect();
                cases.extend([("", otherwise), ("ANY_CODE", otherwise)]);
                cases
            }
            Rule::AsTheRefusal => vec![
                ("NODE_STOP_MODE", Decision::OperatorAction),
                ("FISCAL_REJECTED", Decision::TaxService),
                ("NO_SUCH_REFUSAL", Decision::Undecided),
            ],
        };
        for (code, decision) in cases {
            if decisions::audit(kind, code) != Some(decision) {
                wrong.push(format!("{kind} / {code:?}: not {decision:?}"));
            }
            let class = classify(Source::Audit, kind, code);
            if class != class_of(decision) {
                wrong.push(format!("{kind} / {code:?}: {class:?}, want {decision:?}"));
            }
            let text = explain(Source::Audit, kind, code);
            let its_own = !text.starts_with("Подія журналу");
            if class != ProblemClass::OurDefect && !its_own {
                wrong.push(format!("{kind} / {code:?}: no sentence of its own"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The other half of the table: a refusal code stands once and gets its decision's class.
#[test]
fn every_decided_refusal_gets_its_decisions_class() {
    let mut seen = BTreeSet::new();
    for (code, decision) in REFUSALS {
        assert!(seen.insert(*code), "{code} stands twice");
        assert_eq!(p::safe_code(code), Some(*code), "{code} is no code token");
        assert_eq!(decisions::refusal(code), Some(*decision), "{code}");
        assert_eq!(
            classify(Source::Refusal, p::KIND_INGRESS_REFUSED, code),
            class_of(*decision),
            "{code}"
        );
    }
}

/// What was decided about the audit kinds, written down a second time: a kind that moves from one
/// class to another moves here too, on purpose. What is neither here nor `Undecided` is `Ours`.
const AUDIT_DECIDED: &[(Decision, &str)] = &[
    (
        Decision::Environment,
        "AUTO_GO_OFFLINE BOOT_SENT_PROBE_DEFERRED FIREWALL_RULE_NOT_SET \
         INBOX_REAPER_STOPPED_BEFORE_DOCUMENT \
         NODE_STATE_BOOT_CRYPTO_DEGRADED_PRESERVED NODE_STATE_BOOT_OFFLINE_REFUSAL \
         OFFLINE_CODES_REQUEST_NOT_SENT OFFLINE_DRAIN_INTERRUPTED \
         OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ OFFLINE_SESSION_END_NOT_SIGNED \
         OPERATOR_KEY_LOAD_FAILED PC_CLOCK_SKEWED \
         REGISTER_ADOPT_NOT_ASKED RETURN_ONLINE_PROBE_FAILED \
         RETURN_ONLINE_PROBE_FN_SKIPPED_NO_SIGNER SEND_NEVER_LEFT_ABORTED \
         STAGE_ACQUIRE_CRYPTO_DEGRADED_REFUSED STAGE_ACQUIRE_GOING_ONLINE_REFUSED \
         SUPERVISOR_DPS_UNREACHABLE_AT_BOOT TIP_GUARD_PROBE_DEFERRED WRITE_GATE_SIBLING_PENDING",
    ),
    (
        Decision::TaxService,
        "AUTO_Z_QUIESCENCE_PENDING BOOT_ER_PROBE_DEFERRED BOOT_KVT1_HOLD_DEFERRED \
         BOOT_LEDGER_WITHOUT_NODE_STATE_DEREGISTERED REGISTER_DEREGISTERED \
         REGISTER_DEREGISTERED_REFUSED REGISTRATION_NOT_CONFIRMED \
         REGISTRATION_NOT_CONFIRMED_OVER_STOP \
         CONVERGE_ER_PROBE_DEFERRED CONVERGE_SUPERSEDED_SHIFT_HELD \
         HELD_REFUSED_BEHIND_OWN_REQUEST HELD_RESEND_INTENT \
         HELD_RESEND_RESULT HELD_TRANSIENT_PROBE INLINE_CONFIRM_EMPTY_ANSWER INLINE_SEND_REJECT \
         INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED INLINE_SHIFT_OPEN_REJECT \
         INLINE_Z_CLOSE_REJECT INLINE_Z_QUIESCENCE_PENDING INLINE_Z_REFUSED_SHIFT_REOPENED \
         KVT2_CONFIRM_HOLD KVT2_CONFIRM_PROLONGED_HOLD OFFLINE_CODES_REQUEST_AMBIGUOUS \
         OFFLINE_CODES_REQUEST_REFUSED OFFLINE_DRAIN_PARTIAL OFFLINE_TAIL_RECHAINED \
         SENT_DOCUMENT_WAITS_ANSWER_BEHIND SHIFT_BOOT_REFUSED_CLOSE_REOPENED \
         SHIFT_BOOT_REFUSED_OPEN_RECOVERED STAGE_ACQUIRE_WAITS_TAX_SERVICE_REFUSED \
         TAX_ANSWER_ID_CONTENT_DISAGREE \
         TAX_SERVICE_REFUSED_QUESTION TIP_GUARD_DEFERRED_ANSWER_BEHIND \
         TIP_GUARD_DEFERRED_EMPTY_ANSWER TIP_SUPERSEDED Z_OVER_UNCONFIRMED_DOCUMENT",
    ),
    (
        Decision::OperatorAction,
        "ACCEPTED_RULING_NOT_CONFIRMED ADMIN_BACKUP_RESTORED ADMIN_OPERATOR_REGISTRATION_FAILED \
         ADMIN_SEED_OFFLINE_CODES ADMIN_STOP_MODE_RESET ADMIN_TIP_BLOCK_KEPT ADMIN_UI_LOCKED \
         ADMIN_UI_LOGIN_FAILED AUTO_GO_OFFLINE_NOT_ENTERED AUTO_Z_ATTEMPTS_EXHAUSTED \
         BACKUP_ON_SAME_DEVICE CASHIER_KEY_SWITCH_FAILED COLLECTOR_OFFLINE_WISH_REFUSED \
         CONFIG_KEY_DEPRECATED_IGNORED CONTROL_CHANNEL_REFUSED DELIVERY_RESUME_REFUSED \
         DELIVERY_RETRY_REFUSED EXCISE_STAMP_RESALE_OBSERVED HELD_NEEDS_A_PERSON \
         HOT_ADD_ENVIRONMENT_MISMATCH HOT_ADD_PREFLIGHT_FAILED INGRESS_CALLER_REFUSED \
         INGRESS_EXCISE_REFUSED \
         INGRESS_EXCISE_STAMP_REFUSED INGRESS_EXCISE_WARNING_ORDINARY_CODE \
         INGRESS_EXCISE_WARNING_ORDINARY_GROUP INGRESS_EXCISE_WARNING_SPIRITS_NO_STAMP \
         INGRESS_LISTENER_FN_NOT_PROVISIONED INLINE_CASHIER_SHIFT_OPEN_ELSEWHERE \
         INLINE_Z_NO_OPEN_SHIFT INV21_CASH_INSUFFICIENT_IN_LEASE \
         NODE_STATE_BOOT_STOP_MODE_PRESERVED \
         NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT NOT_ACCEPTED_RULING_UNPROVEN \
         OFFLINE_BEGIN_ATTEMPTS_EXHAUSTED OFFLINE_BEGIN_REFUSED_OPENER_KEY_UNAVAILABLE \
         OFFLINE_CODES_POOL_CANNOT_BE_FILLED OFFLINE_DRAIN_FN_STOP_MODE \
         OFFLINE_END_ATTEMPTS_EXHAUSTED OFFLINE_SESSION_END_REFUSED \
         OFFLINE_LIFECYCLE_CODE_POOL_EMPTY_REFUSED OFFLINE_MONTH_168H_PASSED_LIMIT_LIFTED \
         OFFLINE_SESSION_36H_PASSED_LIMIT_LIFTED OFFLINE_SESSION_ABORTED \
         OFFLINE_SHIFT_CLOSE_REFUSED OFFLINE_Z_REPORT_BACKLOG_DRAIN_PENDING_REFUSED \
         OPERATOR_COMPLETION OPERATOR_DELIVERY_RETRY OPERATOR_ORPHAN_FN PAGE_LISTENER_NOT_SERVING \
         POST_LOCAL_CLOSE_SALE_REFUSED REGISTER_ADOPT_REFUSED REGISTER_HAS_NO_LISTENER \
         REGISTRY_RELOAD_DEFERRED_SHIFT_OPEN REGISTRY_RELOAD_KEPT_OLD_BINDING \
         REGISTRY_RELOAD_REGISTER_NEEDS_RESTART REQUEST_REFUSED_CASHIER_KEY_CHANGING \
         REQUEST_REFUSED_CASHIER_KEY_UNAVAILABLE REQUEST_REFUSED_CASHIER_NOT_REGISTERED \
         RETURN_ONLINE_PROBE_INTERVAL_CLAMPED RULED_OUT_Z_NUMBER_LEFT_AS_GAP \
         SHIFT_CLOSE_BY_OTHER_CASHIER SHIFT_CLOSING_IN_FLIGHT_OP_REFUSED SHIFT_FORCE_SEAM_REFUSED \
         SHIFT_FORCE_TO_ERROR SHIFT_FORCE_TO_MANUAL_RECONCILIATION SHIFT_OPEN_MISSING_CASHIER \
         SHIFT_OPEN_PENDING_DRAIN_OP_REFUSED SHIFT_OPEN_REFUSED_KEY_EXPIRING \
         SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION SHIFT_RELEASE_REFUSED \
         SHIFT_RELEASE_REFUSED_AT_Z SHIFT_RELEASE_REFUSED_NOT_SENIOR SHIFT_SENIOR_CLOSE_REFUSED \
         SIGNER_CASHIER_MISMATCH STAGE_ACQUIRE_BLOCKED_REFUSED STAGE_ACQUIRE_STOP_MODE_REFUSED \
         SUPERVISOR_ENVIRONMENT_MISMATCH TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT \
         TIP_GUARD_BLOCK_KEPT_AT_BOOT TIP_GUARD_DEFERRED_UNDECIDED_DOCUMENT \
         TIP_GUARD_STALE_LEDGER TLS_CERTIFICATE_EXPIRES UPDATE_INSTALL_REFUSED_SECOND_SIGNATURE \
         UPDATE_WAITED_FOR_CLOSED_SHIFT VAT_NUMBER_DIFFERS_FROM_TAX_SERVICE",
    ),
    (Decision::KnownDifference, "IDEMPOTENCY_CONFLICT"),
    (
        Decision::NotAProblem,
        "ADMIN_GO_OFFLINE ADMIN_GO_ONLINE ADMIN_TIP_BLOCK_LIFTED AUTO_REPLENISH_AMBIGUOUS \
         AUTO_REPLENISH_REFUSED DELIVERY_RESUMED_AFTER_STOP DELIVERY_RETRY_ACCEPTED \
         HELD_AUTO_RESOLVED INLINE_REFUSED_DOC_ABORTED KVT1_HELD_BY_NEWER_CHAIN_CHECK \
         REGISTER_ADOPTED_FROM_TAX_SERVICE REGISTER_ADOPT_Z_COUNTER_RAISED \
         REGISTRATION_CHECK_NOT_REGISTERED \
         SEND_NEVER_LEFT_REISSUED SENT_HELD_BY_NEWER_CHAIN_CHECK SHIFT_ABORTED_DOCUMENT_UNDONE \
         TIP_GUARD_BLOCK_LIFTED_AT_BOOT UPDATE_RESOLVED UPDATE_SWAPPED",
    ),
];

/// The same for the refusal codes.
const REFUSALS_DECIDED: &[(Decision, &str)] = &[
    (
        Decision::Environment,
        "DPS_UNREACHABLE NODE_CRYPTO_DEGRADED NODE_GOING_ONLINE REQUEST_BODY_TIMEOUT \
         SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE WRITE_GATE_SIBLING_PENDING",
    ),
    (
        Decision::TaxService,
        "FISCAL_REJECTED NODE_WAITS_TAX_SERVICE REGISTER_DEREGISTERED Z_QUIESCENCE_PENDING",
    ),
    (
        Decision::OperatorAction,
        "AWAITS_OPERATOR_RULING CALLER_KEY_INVALID CALLER_KEY_REQUIRED HOST_NOT_ALLOWED \
         HTTPS_REQUIRED ORIGIN_NOT_ALLOWED CASHIER_KEY_CHANGING CASHIER_KEY_UNAVAILABLE \
         CASHIER_NOT_REGISTERED CASHIER_SHIFT_OPEN_ELSEWHERE CASH_CAP_EXCEEDED CASH_INSUFFICIENT \
         CASH_INSUFFICIENT_IN_LEASE EXCISE_SALE_NOT_ALLOWED EXCISE_STAMP_COUNT_MISMATCH \
         EXCISE_STAMP_INVALID EXCISE_STAMP_REPEATED EXCISE_UKTZED_REQUIRED FN_NOT_PROVISIONED \
         NODE_BLOCKED NODE_STOP_MODE NO_OPEN_SHIFT OFFLINE_CODES_TOO_FEW_FOR_SHIFT \
         OFFLINE_CODES_TOO_FEW_TO_CLOSE OFFLINE_CODE_POOL_EXHAUSTED OFFLINE_CODE_RESERVE_HELD \
         OFFLINE_LIFECYCLE_POOL_EMPTY OFFLINE_MONTH_LIMIT_EXCEEDED OFFLINE_SESSION_LIMIT_EXCEEDED \
         OFFLINE_SHIFT_CLOSE_NOT_SUPPORTED OPERATOR_KEY_EXPIRING POST_LOCAL_CLOSE_SALE_REFUSED \
         SHIFT_ALREADY_OPEN SHIFT_CLOSE_BY_OTHER_CASHIER SHIFT_CLOSING_IN_FLIGHT \
         SHIFT_DURATION_LIMIT_EXCEEDED SHIFT_IN_ERROR SHIFT_MANUAL_RECON \
         SHIFT_OPENER_KEY_UNAVAILABLE SHIFT_OPEN_MISSING_CASHIER SHIFT_OPEN_PENDING_DRAIN \
         SHIFT_RELEASE_CLOSE_DOCUMENT_PRESENT SHIFT_RELEASE_DELIVERY_PENDING \
         SHIFT_RELEASE_DETACHED_SHIFT_PRESENT SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT \
         SHIFT_RELEASE_NEEDS_SENIOR_CASHIER SHIFT_RELEASE_NODE_MODE \
         SHIFT_RELEASE_NOT_IN_MANUAL_RECONCILIATION SHIFT_RELEASE_NO_RULING \
         SHIFT_RELEASE_NO_SUBMITTED_TIP SHIFT_RELEASE_SEED_NOT_CHAIN_TIP \
         SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE SHIFT_RELEASE_SESSION_UNDELIVERED \
         SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED SHIFT_RELEASE_TIP_DIVERGED \
         SIGNER_CASHIER_MISMATCH Z_REPORT_BACKLOG_DRAIN_PENDING",
    ),
    (
        Decision::KnownDifference,
        "ACQUIRER_SLIP_FORM_MISMATCH ACQUIRER_SLIP_ON_CASH ARTICLE_CODE_INVALID BAD_REQUEST_KEY \
         CASH_ROUNDING_NOT_SUPPORTED CASH_ROUNDING_NOT_TEN_KOPECKS CASH_ROUNDING_TOO_LARGE \
         CASH_ROUNDING_TOTAL_NOT_POSITIVE CASH_ROUNDING_WITHOUT_CASH CHANGE_EXCEEDS_CASH \
         CONTENT_TYPE_NOT_ALLOWED \
         DECLARED_TOTAL_MISMATCH DOCUMENT_TEXT_INVALID EMPTY_GOODS EPZ_MALFORMED_CARD_LEG \
         EPZ_PAYMENT_ID_TOO_LOW FN_MISMATCH IDEMPOTENCY_CONFLICT IDEMPOTENCY_KEY_RESERVED \
         INACTIVE_PAYMENT_METHOD INBOX_REJECTED INVALID_CASHIER_ID MISSING_ITEM_CODE \
         MISSING_PAYMENT_METHOD PAYMENT_FORM_INDEX_INVALID PAYMENT_SLOT_KIND_MISMATCH \
         RAW_FRAMES_UNSUPPORTED READ_ONLY_COMMAND RECEIPT_DISCOUNT_NOT_SUPPORTED \
         RECEIPT_DISCOUNT_REFUSED RETURN_CHECK_NUMBER_INVALID RETURN_CHECK_NUMBER_NOT_SUPPORTED \
         RETURN_PAYMENTS_MISMATCH SCHEMA_VERSION_MISMATCH SECONDARY_TAX_REQUIRES_DUAL_MODE \
         TAX_GROUP_NOT_ALLOWED UNDERPAYMENT_REFUSED UNSUPPORTED_COMMAND UNSUPPORTED_COMMAND_TYPE \
         VALUE_OVERFLOW ZERO_PAYMENT_AMOUNT ZERO_PRICE_LINE ZERO_QUANTITY_LINE",
    ),
];

/// Nothing leaves "possibly our defect", and nothing comes back, unnoticed: the two tables agree
/// with the lists above, both ways. `(kind, decision)` — the ones that differ, named.
#[test]
fn what_is_not_ours_is_exactly_what_was_decided() {
    for (decision, words) in AUDIT_DECIDED {
        let table: BTreeSet<&str> = AUDIT
            .iter()
            .filter(|k| k.rule == Rule::Always(*decision))
            .map(|k| k.kind)
            .collect();
        let differ: Vec<_> = table.symmetric_difference(&set(words)).copied().collect();
        assert_eq!(differ, Vec::<&str>::new(), "audit kinds, {decision:?}");
    }
    for (decision, words) in REFUSALS_DECIDED {
        let table: BTreeSet<&str> = REFUSALS
            .iter()
            .filter(|(_, d)| d == decision)
            .map(|(code, _)| *code)
            .collect();
        let differ: Vec<_> = table.symmetric_difference(&set(words)).copied().collect();
        assert_eq!(differ, Vec::<&str>::new(), "refusals, {decision:?}");
    }
    // The four kinds decided by the row's code (`UPDATE_SECOND_SIGNATURE`'s codes: the last test of
    // `self_update_second_signature.rs`).
    let by_code: BTreeSet<&str> = AUDIT
        .iter()
        .filter(|k| !matches!(k.rule, Rule::Always(_)))
        .map(|k| k.kind)
        .collect();
    assert_eq!(
        by_code,
        set("AUTO_Z_SCHEDULED_ESCALATED AUTO_Z_SHIFT_LIMIT_ESCALATED \
             INLINE_SEND_NEVER_LEFT_REFUSED UPDATE_SECOND_SIGNATURE")
    );
    let never_left = "INLINE_SEND_NEVER_LEFT_REFUSED";
    assert_eq!(
        classify(Source::Audit, never_left, "DPS_UNREACHABLE"),
        ProblemClass::Environment
    );
    assert_eq!(
        classify(Source::Audit, never_left, "INTERNAL_ERROR"),
        ProblemClass::OurDefect
    );
    for kind in ["AUTO_Z_SCHEDULED_ESCALATED", "AUTO_Z_SHIFT_LIMIT_ESCALATED"] {
        for (code, class) in [
            ("NODE_STOP_MODE", ProblemClass::OperatorAction),
            ("NODE_WAITS_TAX_SERVICE", ProblemClass::TaxService),
            ("DPS_UNREACHABLE", ProblemClass::Environment),
            ("FISCAL_REJECTED", ProblemClass::TaxService),
            ("AUTO_Z_INBOX_CONFLICT", ProblemClass::OurDefect),
        ] {
            assert_eq!(classify(Source::Audit, kind, code), class, "{kind} {code}");
        }
    }
    // The outcome of a send is not known: the tax service's matter, asked for by the gateway.
    assert_eq!(
        classify(Source::Dps, "STAGE_SEND_PROBE_REQUIRED", ""),
        ProblemClass::TaxService
    );
}

/// THE RATCHET. `Undecided` is a place-holder for a kind or a code written for several causes, one
/// of them ours. These two numbers may only GO DOWN: a new row is decided when it is added; to
/// decide an old one, split it or tell its causes apart by a code, then lower the number.
#[test]
fn the_number_of_undecided_entries_only_goes_down() {
    let kinds = AUDIT
        .iter()
        .filter(|k| {
            matches!(
                k.rule,
                Rule::Always(Decision::Undecided)
                    | Rule::ForCode {
                        otherwise: Decision::Undecided,
                        ..
                    }
            )
        })
        .count();
    assert_eq!(kinds, 44, "undecided audit kinds");
    let codes = REFUSALS
        .iter()
        .filter(|(_, d)| *d == Decision::Undecided)
        .count();
    assert_eq!(codes, 6, "undecided refusal codes");
}

/// A row decided to be no problem — it ended well, or another row carries the event — stays in the
/// audit log and never reaches the journal, whatever its severity.
#[tokio::test]
async fn a_row_decided_to_be_no_problem_is_not_journaled() {
    let d = db().await;
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()));
    let mut written = 0;
    for entry in AUDIT {
        if entry.rule == Rule::Always(Decision::NotAProblem) {
            for severity in [Severity::Warning, Severity::Critical] {
                audit_log::append(&d.main, "fn", FN, entry.kind, severity, None, None)
                    .await
                    .unwrap();
                written += 1;
            }
        }
    }
    assert!(written > 0);
    warn(&d.main, "PC_CLOCK_SKEWED").await;
    let done = j.tick().await.unwrap();
    assert_eq!(done.recorded, 1, "the clock alone");
    let kinds: Vec<String> = store::list(&d.main, None)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.kind)
        .collect();
    assert_eq!(kinds, ["PC_CLOCK_SKEWED"]);
    let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE entity_type = 'fn'")
        .fetch_one(&d.main)
        .await
        .unwrap();
    assert_eq!(
        kept,
        written + 1,
        "every row stays, the clock's one beside them"
    );
}

/// The audit log's sentinel (`test-support`): nobody can add a row at Warning or above without
/// deciding what it is. An undecided kind and one that is no kind token stop the writer, by both
/// doors; a decided one, the send stage's, an Info row and a test's own row pass.
#[tokio::test]
async fn an_undecided_audit_kind_cannot_be_written() {
    let d = db().await;
    let write = |event: &'static str, severity: Severity, in_tx: bool| {
        let pool = d.main.clone();
        tokio::spawn(async move {
            if in_tx {
                with_immediate(&pool, move |tx| {
                    Box::pin(async move {
                        audit_log::append_tx(tx, "fn", FN, event, severity, None, None).await?;
                        Ok::<_, anyhow::Error>(())
                    })
                })
                .await
                .unwrap();
            } else {
                audit_log::append(&pool, "fn", FN, event, severity, None, None)
                    .await
                    .unwrap();
            }
        })
    };
    for in_tx in [false, true] {
        for (event, severity) in [
            ("SOMETHING_UNHEARD_OF", Severity::Warning),
            ("SOMETHING_UNHEARD_OF", Severity::Error),
            ("SOMETHING_UNHEARD_OF", Severity::Critical),
            ("STAGE_SEND_SOMETHING_NEW", Severity::Warning),
            ("pc_clock_skewed", Severity::Warning),
        ] {
            let refused = write(event, severity, in_tx).await.unwrap_err();
            let said = refused.into_panic();
            let said = said.downcast_ref::<String>().expect("a message");
            assert!(
                said.contains(event) && said.contains("src/problems/decisions.rs"),
                "{said}"
            );
        }
        for (event, severity) in [
            ("PC_CLOCK_SKEWED", Severity::Warning),
            ("STAGE_SEND_REJECTED", Severity::Critical),
            ("SOMETHING_UNHEARD_OF", Severity::Info),
            ("TEST_ANYTHING", Severity::Critical),
        ] {
            assert!(write(event, severity, in_tx).await.is_ok(), "{event}");
        }
    }
    let written: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE entity_type = 'fn'")
            .fetch_one(&d.main)
            .await
            .unwrap();
    assert_eq!(written, 8, "the refused rows were not written");
}

// ── a tick ───────────────────────────────────────────────────────────────────────────────────

/// A document waiting for the tax service's late answer, a register the tax service no longer
/// holds, a document refused because the register or its signer is not registered, and an offline
/// session's END refused or not signed (the register sells nothing until a person acts) reach the
/// collector without the report's period: a NEW problem of these kinds wakes the reporter — no
/// other kind of the tax service's does, and its repeat does not.
#[tokio::test]
async fn a_document_waiting_for_a_late_answer_wakes_the_reporter_and_no_other_tax_service_problem()
{
    let d = db().await;
    let wake = Arc::new(tokio::sync::Notify::new());
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()))
        .with_wake(wake.clone());
    for (event, wakes) in [
        ("KVT2_CONFIRM_HOLD", false),
        ("TIP_GUARD_DEFERRED_ANSWER_BEHIND", false),
        ("SENT_DOCUMENT_WAITS_ANSWER_BEHIND", true),
        ("REGISTER_DEREGISTERED", true),
        ("STAGE_SEND_FN_NOT_REGISTERED", true),
        ("OFFLINE_SESSION_END_REFUSED", true),
        ("OFFLINE_SESSION_END_NOT_SIGNED", true),
    ] {
        warn(&d.main, event).await;
        let summary = j.tick().await.unwrap();
        assert_eq!(
            (summary.new_problems, summary.new_our_defects),
            (1, 0),
            "{event}"
        );
        assert_eq!(woken(&wake).await, wakes, "{event}");
    }
    warn(&d.main, "SENT_DOCUMENT_WAITS_ANSWER_BEHIND").await;
    assert_eq!(j.tick().await.unwrap().new_problems, 0);
    assert!(!woken(&wake).await, "a repeat wakes nobody");
}

#[tokio::test]
async fn a_tick_counts_what_it_recorded_and_wakes_the_reporter_only_for_a_new_defect() {
    let d = db().await;
    let wake = Arc::new(tokio::sync::Notify::new());
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()))
        .with_wake(wake.clone());
    // One suspected defect, two problems of the surroundings.
    warn(&d.main, "TEST_UNHEARD_OF").await;
    warn(&d.main, "PC_CLOCK_SKEWED").await;
    warn(&d.main, "RETURN_ONLINE_PROBE_FAILED").await;
    assert_eq!(
        j.tick().await.unwrap(),
        TickSummary {
            recorded: 3,
            new_problems: 3,
            new_our_defects: 1,
        }
    );
    assert!(woken(&wake).await, "a new defect wakes the reporter");

    // A repeat: recorded, nothing new.
    warn(&d.main, "TEST_UNHEARD_OF").await;
    assert_eq!(
        j.tick().await.unwrap(),
        TickSummary {
            recorded: 1,
            new_problems: 0,
            new_our_defects: 0,
        }
    );
    assert!(!woken(&wake).await, "a repeat wakes nobody");

    // A new problem of the surroundings only.
    warn(&d.main, "OPERATOR_KEY_LOAD_FAILED").await;
    assert_eq!(
        j.tick().await.unwrap(),
        TickSummary {
            recorded: 1,
            new_problems: 1,
            new_our_defects: 0,
        }
    );
    assert!(
        !woken(&wake).await,
        "no new defect: the reporter keeps its period"
    );

    // Every row names the version that saw it: the package version (+ the commit when the
    // build was given one).
    let r = rows(&d.main).await;
    assert_eq!(r.len(), 4);
    for row in &r {
        match option_env!("PRRO_GIT_SHA") {
            None => assert_eq!(row.gateway_version, env!("CARGO_PKG_VERSION")),
            Some(_) => assert!(row
                .gateway_version
                .starts_with(concat!(env!("CARGO_PKG_VERSION"), "+"))),
        }
    }
}

#[tokio::test]
async fn store_record_says_whether_the_row_is_new() {
    let d = db().await;
    let occ = Occurrence {
        source: Source::Dps,
        kind: "STAGE_SEND_REJECTED".into(),
        code: "-5".into(),
        fiscal_number: FN.into(),
        count: 1,
        first_seen_at: "2026-12-01 10:00:00".into(),
        last_seen_at: "2026-12-01 10:00:00".into(),
        document_id: None,
    };
    assert!(store::record(&d.main, &occ, "v").await.unwrap(), "new");
    assert!(
        !store::record(&d.main, &occ, "v").await.unwrap(),
        "a repeat"
    );
}

#[tokio::test]
async fn a_backlog_longer_than_one_batch_is_read_in_one_tick() {
    let d = db().await;
    let n = journal::AUDIT_BATCH + 1;
    sqlx::query(
        "WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < ?1) \
         INSERT INTO audit_log (entity_type, entity_id, event_type, severity) \
         SELECT 'fn', ?2, 'SOMETHING_UNHEARD_OF', 'WARNING' FROM k",
    )
    .bind(n)
    .bind(FN)
    .execute(&d.main)
    .await
    .unwrap();
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()));
    j.tick().await.unwrap();
    assert_eq!(
        of_kind(&rows(&d.main).await, "SOMETHING_UNHEARD_OF")[0].count,
        n,
        "every row of the backlog in one tick"
    );
    j.tick().await.unwrap();
    assert_eq!(
        of_kind(&rows(&d.main).await, "SOMETHING_UNHEARD_OF")[0].count,
        n,
        "and none of them again"
    );
}

#[tokio::test]
async fn sightings_in_one_tick_keep_the_earliest_first_and_the_latest_last() {
    let d = db().await;
    warn_at(&d.main, "SOMETHING_UNHEARD_OF", "2026-12-01 10:00:00").await;
    warn_at(&d.main, "SOMETHING_UNHEARD_OF", "2026-12-01 09:00:00").await;
    warn_at(&d.main, "SOMETHING_UNHEARD_OF", "2026-12-01 11:00:00").await;
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    let row = of_kind(&r, "SOMETHING_UNHEARD_OF")[0];
    assert_eq!(
        (
            row.count,
            row.first_seen_at.as_str(),
            row.last_seen_at.as_str()
        ),
        (3, "2026-12-01 09:00:00", "2026-12-01 11:00:00")
    );
}

#[tokio::test]
async fn a_send_answered_without_a_status_code_is_named_by_its_outcome() {
    let d = db().await;
    let id = uuid::Uuid::from_u128(0x5151);
    let mut req = *id.as_bytes();
    req[15] ^= 0xEE;
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
             state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
             payload_sha256_canonical) \
         VALUES (?, ?, ?, 1, 'SELL', 'REJECTED', 'b', 't', 'ONLINE', '2026-12-09T06:15:00Z', '{}', ?)",
    )
    .bind(&id.as_bytes()[..])
    .bind(&req[..])
    .bind(FN)
    .bind(&[0u8; 32][..])
    .execute(&d.main)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO transport_trace (document_id, attempt_no, backend_profile_id, \
             transport_profile_id, request_envelope_sha256, completed_at, wire_call_started_at, \
             wire_call_finished_at, outcome_kind, server_status_code) \
         VALUES (?, 1, 'b', 't', ?, '2026-12-09 06:15:02', '2026-12-09 06:15:01', \
                 '2026-12-09 06:15:02', 'RETRYABLE_TRANSPORT', NULL)",
    )
    .bind(&id.as_bytes()[..])
    .bind(&[1u8; 32][..])
    .execute(&d.main)
    .await
    .unwrap();
    audit_log::append(
        &d.main,
        "fiscal_document",
        &format!("DocumentId({id})"),
        "STAGE_SEND_TRANSIENT_RETRY",
        Severity::Warning,
        None,
        Some(r#"{"attempt_no":1}"#),
    )
    .await
    .unwrap();
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    let row = of_kind(&r, "STAGE_SEND_TRANSIENT_RETRY")[0];
    assert_eq!(row.code, "RETRYABLE_TRANSPORT");
    assert_eq!(
        row.class(),
        ProblemClass::Environment,
        "the network, not the tax service"
    );
}

// ── the run marker ───────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn each_start_names_how_the_previous_run_ended() {
    let d = db().await;
    let now = Utc::now();
    let previous = || async {
        store::meta_get(&d.main, journal::META_PREVIOUS_STOP)
            .await
            .unwrap()
    };
    journal::note_start(&d.main, now, "v").await.unwrap();
    assert_eq!(
        previous().await,
        None,
        "the first start has no previous run"
    );
    journal::note_start(&d.main, now, "v").await.unwrap();
    assert_eq!(previous().await.as_deref(), Some("unclean"));
    journal::note_stop(&d.main, true).await.unwrap();
    journal::note_start(&d.main, now, "v").await.unwrap();
    assert_eq!(previous().await.as_deref(), Some("graceful"));
    journal::note_stop(&d.main, false).await.unwrap();
    journal::note_start(&d.main, now, "v").await.unwrap();
    assert_eq!(previous().await.as_deref(), Some("crash"));
}

// ── the watchdog ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_register_that_has_just_entered_a_watched_mode_is_not_stuck_yet() {
    let d = db().await;
    node_state::upsert_initial(&d.main, FN, NodeMode::Online, ShiftState::Opened, 5)
        .await
        .unwrap();
    let clock = TestClock::at(Utc::now());
    let mut j = Journal::new(d.main.clone(), thresholds(), clock.clone());
    j.tick().await.unwrap();
    // Two hours ONLINE, then STOP_MODE: the hours ONLINE do not count toward STOP_MODE.
    clock.advance(Duration::hours(2));
    sqlx::query("UPDATE node_state SET mode = 'STOP_MODE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&d.main)
        .await
        .unwrap();
    j.tick().await.unwrap();
    assert!(
        of_kind(&rows(&d.main).await, p::KIND_NODE_MODE_STUCK).is_empty(),
        "STOP_MODE has just begun"
    );
    clock.advance(Duration::minutes(11));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    let stuck = of_kind(&r, p::KIND_NODE_MODE_STUCK);
    assert_eq!(stuck.len(), 1, "{r:#?}");
    assert_eq!(stuck[0].code, "STOP_MODE");
}

#[tokio::test]
async fn a_held_document_is_a_problem_once_its_threshold_in_minutes_has_passed() {
    let d = db().await;
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd) \
         VALUES (?, 'ONLINE', 'OPENED', 100)",
    )
    .bind(FN)
    .execute(&d.main)
    .await
    .unwrap();
    let doc_bytes = vec![0x11u8; 16];
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, unsigned_xml_sha256, total_sum_kop) \
         VALUES (?, ?, ?, 17, 'SELL', 'SENDING', 'b1', 't1', 'ONLINE', \
            '2026-07-17T12:34:56Z', '{}', ?, ?, 15000)",
    )
    .bind(&doc_bytes)
    .bind(vec![0xEEu8; 16])
    .bind(FN)
    .bind(vec![0u8; 32])
    .bind(vec![0x77u8; 32])
    .execute(&d.main)
    .await
    .unwrap();
    let doc = DocumentId::from_bytes(<[u8; 16]>::try_from(doc_bytes.as_slice()).unwrap());
    let row = NewReservation {
        reservation_id: [0x01; 16],
        document_id: doc,
        fiscal_number: FN.to_string(),
        dps_protocol_id: "FSCO_ZZD".to_string(),
        protocol_contract_version: 1,
        capability_profile_version: None,
        endpoint_config_revision: None,
        envelope_hash: [0xAB; 32],
    };
    with_immediate(&d.main, move |tx| {
        Box::pin(async move {
            delivery_reservation::authorize_submission(tx, row, "2026-07-20T00:00:00Z")
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap();
    with_immediate(&d.main, move |tx| {
        Box::pin(async move {
            delivery_reservation::resume_crashed_reservation(tx, [0x01; 16], FN)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap();
    let held_since: String = sqlx::query_scalar(
        "SELECT updated_at FROM delivery_reservation WHERE apply_state = 'PENDING_APPLY'",
    )
    .fetch_one(&d.main)
    .await
    .unwrap();
    let held_since = NaiveDateTime::parse_from_str(&held_since, "%Y-%m-%d %H:%M:%S")
        .unwrap()
        .and_utc();

    // The default threshold is 60 minutes: held 59 minutes is not yet a problem …
    let clock = TestClock::at(held_since + Duration::minutes(59));
    let mut j = Journal::new(d.main.clone(), thresholds(), clock.clone());
    j.tick().await.unwrap();
    assert!(of_kind(&rows(&d.main).await, p::KIND_HELD_DOCUMENT).is_empty());
    // … 61 minutes is.
    clock.advance(Duration::minutes(2));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    let held = of_kind(&r, p::KIND_HELD_DOCUMENT);
    assert_eq!(held.len(), 1, "{r:#?}");
    assert_eq!(held[0].class(), ProblemClass::OperatorAction);
    assert_eq!(held[0].last_document_id.as_deref(), Some(&doc_bytes[..]));
}

// ── crash records and log call sites ─────────────────────────────────────────────────────────

fn write_crash(dir: &Path, name: &str, location: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let record = prro::telemetry::crash::CrashRecord {
        at: "2026-12-10T10:00:00Z".into(),
        version: "0".into(),
        git_sha: None,
        pid: 1,
        thread: None,
        location: Some(location.into()),
        message: "boom".into(),
        backtrace: vec![],
    };
    std::fs::write(dir.join(name), serde_json::to_vec(&record).unwrap()).unwrap();
}

#[tokio::test]
async fn a_crash_record_counts_once_and_an_unsafe_location_is_withheld() {
    let d = db().await;
    let extra = quiet_extra(d.dir.path());
    write_crash(
        &extra.crashes_dir,
        "crash-1000-1-0.json",
        "prro/src/x.rs:10",
    );
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()))
        .with_extra(extra.clone());
    j.tick().await.unwrap();
    let panics = |r: &[ProblemRow]| {
        let mut v: Vec<(String, i64)> = of_kind(r, p::KIND_PANIC)
            .iter()
            .map(|x| (x.code.clone(), x.count))
            .collect();
        v.sort();
        v
    };
    assert_eq!(
        panics(&rows(&d.main).await),
        vec![("prro/src/x.rs:10".to_string(), 1)]
    );
    j.tick().await.unwrap();
    assert_eq!(
        panics(&rows(&d.main).await),
        vec![("prro/src/x.rs:10".to_string(), 1)],
        "a record is read once"
    );
    write_crash(
        &extra.crashes_dir,
        "crash-2000-1-0.json",
        r"C:\Users\Іван Петренко\каса.rs:5",
    );
    j.tick().await.unwrap();
    assert_eq!(
        panics(&rows(&d.main).await),
        vec![(String::new(), 1), ("prro/src/x.rs:10".to_string(), 1)],
        "a location with a name in it is withheld whole"
    );
}

fn warn_here() {
    tracing::warn!(target: "teeth", "a warning");
}

fn error_here() {
    tracing::error!(target: "teeth", "an error");
}

#[tokio::test]
async fn log_call_sites_count_by_their_growth_and_by_their_level() {
    use tracing_subscriber::layer::SubscriberExt;
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(prro::telemetry::logs::ErrorCountLayer),
    );
    let d = db().await;
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()))
        .with_extra(quiet_extra(d.dir.path()));
    let mine = |r: &[ProblemRow], kind: &str| -> Vec<i64> {
        r.iter()
            .filter(|x| x.kind == kind && x.code.contains("problem_journal_teeth.rs:"))
            .map(|x| x.count)
            .collect()
    };
    warn_here();
    warn_here();
    error_here();
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(mine(&r, p::KIND_LOG_WARN), vec![2], "{r:#?}");
    assert_eq!(mine(&r, p::KIND_LOG_ERROR), vec![1]);
    warn_here();
    warn_here();
    warn_here();
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(mine(&r, p::KIND_LOG_WARN), vec![5], "grew by three");
    assert_eq!(mine(&r, p::KIND_LOG_ERROR), vec![1], "did not grow");
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(mine(&r, p::KIND_LOG_WARN), vec![5], "nothing new");
    assert_eq!(mine(&r, p::KIND_LOG_ERROR), vec![1]);
}

// ── memory, disk, database size ──────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn rss() -> u64 {
    prro::telemetry::sysinfo::process_memory()
        .rss
        .expect("VmRSS")
}

/// Touched memory (a non-zero fill writes every page), kept until dropped.
#[cfg(target_os = "linux")]
fn ballast(bytes: u64) -> Vec<u8> {
    std::hint::black_box(vec![1u8; usize::try_from(bytes).unwrap()])
}

#[cfg(target_os = "linux")]
fn memory_extra(dir: &Path, limit: u64, growth_percent: u64) -> Extra {
    Extra {
        memory_limit_bytes: limit,
        memory_growth_percent: growth_percent,
        ..quiet_extra(dir)
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn memory_growth_is_measured_against_the_sample_a_full_day_old() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let mut j = Journal::new(d.main.clone(), thresholds(), clock.clone()).with_extra(memory_extra(
        d.dir.path(),
        u64::MAX,
        100,
    ));
    // The start, and the first sample of a process that has lived a day.
    j.tick().await.unwrap();
    clock.advance(Duration::hours(24));
    j.tick().await.unwrap();
    // Exactly 24 h later that sample is still the day's oldest; the process has tripled.
    clock.advance(Duration::hours(24));
    let grown = ballast((2 * rss()).max(128 << 20));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(of_kind(&r, p::KIND_MEMORY_GROWTH).len(), 1, "{r:#?}");
    assert!(
        of_kind(&r, p::KIND_MEMORY_HIGH).is_empty(),
        "under its limit"
    );
    drop(grown);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_jump_within_the_first_hour_is_not_a_days_growth() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    // Any process is above a 1-byte limit.
    let mut j = Journal::new(d.main.clone(), thresholds(), clock.clone()).with_extra(memory_extra(
        d.dir.path(),
        1,
        100,
    ));
    j.tick().await.unwrap();
    clock.advance(Duration::hours(1));
    let grown = ballast((2 * rss()).max(128 << 20));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert!(of_kind(&r, p::KIND_MEMORY_GROWTH).is_empty(), "{r:#?}");
    assert_eq!(of_kind(&r, p::KIND_MEMORY_HIGH).len(), 1, "over its limit");
    drop(grown);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn memory_that_shrank_is_no_growth_even_with_no_allowance() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let mut j = Journal::new(d.main.clone(), thresholds(), clock.clone()).with_extra(memory_extra(
        d.dir.path(),
        u64::MAX,
        0,
    ));
    // The start; a day later the base.
    j.tick().await.unwrap();
    clock.advance(Duration::hours(24));
    let big = ballast(256 << 20);
    let before = rss();
    j.tick().await.unwrap();
    drop(big);
    assert!(
        rss() + (64 << 20) < before,
        "precondition: the ballast went back"
    );
    clock.advance(Duration::hours(23));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert!(of_kind(&r, p::KIND_MEMORY_GROWTH).is_empty(), "{r:#?}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_small_growth_within_its_allowance_is_no_problem() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let mut j = Journal::new(d.main.clone(), thresholds(), clock.clone()).with_extra(memory_extra(
        d.dir.path(),
        u64::MAX,
        50,
    ));
    // The start; a day later the base.
    j.tick().await.unwrap();
    clock.advance(Duration::hours(24));
    let base = ballast(256 << 20);
    j.tick().await.unwrap();
    clock.advance(Duration::hours(23));
    // About a tenth more: under half again.
    let more = ballast(32 << 20);
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert!(of_kind(&r, p::KIND_MEMORY_GROWTH).is_empty(), "{r:#?}");
    drop((base, more));
}

const MB: u64 = 1 << 20;

/// A journal that reads the memory from `memory` (bytes) instead of the process: the default
/// allowance of half again (50 %), the limit `limit` bytes.
fn set_memory_journal(
    d: &Db,
    clock: &Arc<TestClock>,
    memory: &Arc<AtomicU64>,
    limit: u64,
) -> Journal {
    let reading = memory.clone();
    Journal::new(d.main.clone(), thresholds(), clock.clone())
        .with_extra(Extra {
            memory_limit_bytes: limit,
            memory_growth_percent: 50,
            ..quiet_extra(d.dir.path())
        })
        .with_memory_reading(move || Some(reading.load(Ordering::SeqCst)))
}

/// One tick an hour, for each hour of `hours` (the first now, then an hour later each): the
/// memory is `bytes(hour)` at the tick. The hours at which "memory grew" was raised anew (its
/// count went up).
async fn growth_raised_at(
    d: &Db,
    j: &mut Journal,
    clock: &TestClock,
    memory: &AtomicU64,
    hours: std::ops::RangeInclusive<i64>,
    bytes: impl Fn(i64) -> u64,
) -> Vec<i64> {
    let count = |r: Vec<ProblemRow>| -> i64 {
        r.iter()
            .filter(|x| x.kind == p::KIND_MEMORY_GROWTH)
            .map(|x| x.count)
            .sum()
    };
    let mut seen = count(rows(&d.main).await);
    let mut raised = Vec::new();
    for hour in hours {
        memory.store(bytes(hour), Ordering::SeqCst);
        j.tick().await.unwrap();
        let now = count(rows(&d.main).await);
        if now > seen {
            raised.push(hour);
        }
        seen = now;
        clock.advance(Duration::hours(1));
    }
    raised
}

/// A start's warm-up is no growth: 21 MB just started, 32 MB from the second hour on (half
/// again and more: +52 %), flat for three days — never raised. Every hour is looked at, the
/// 23rd, 24th, 47th, 48th and 72nd among them; a base from the first day raised it at the 23rd.
#[tokio::test]
async fn memory_warming_up_after_a_start_is_no_growth() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let memory = Arc::new(AtomicU64::new(0));
    let mut j = set_memory_journal(&d, &clock, &memory, u64::MAX);
    let raised = growth_raised_at(&d, &mut j, &clock, &memory, 0..=72, |hour| {
        if hour == 0 {
            21 * MB
        } else {
            32 * MB
        }
    })
    .await;
    assert_eq!(raised, Vec::<i64>::new());
}

/// Growth after the warm-up: flat 32 MB for the first day, then +60 % a day. The base is the
/// sample of the 24th hour; it is 23 h old at the 47th hour — raised there (+56 % by then), not
/// an hour sooner, and once: the growth lasts to the 96th hour.
#[tokio::test]
async fn memory_growing_after_the_warm_up_is_raised_from_the_47th_hour() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let memory = Arc::new(AtomicU64::new(0));
    let mut j = set_memory_journal(&d, &clock, &memory, u64::MAX);
    let raised = growth_raised_at(&d, &mut j, &clock, &memory, 0..=96, |hour| {
        let days = (hour - 24).max(0) as f64 / 24.0;
        (32.0 * MB as f64 * 1.6f64.powf(days)) as u64
    })
    .await;
    assert_eq!(raised, vec![47]);
}

/// Growth that stops: 32 MB, 64 MB from the 31st hour — raised at the 47th. The problem goes
/// out at the 55th, when the day's base is the 31st hour's 64 MB too: the memory doubling again
/// at the 56th raises it anew.
#[tokio::test]
async fn memory_growth_that_stops_goes_out_when_the_days_base_has_caught_up() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let memory = Arc::new(AtomicU64::new(0));
    let mut j = set_memory_journal(&d, &clock, &memory, u64::MAX);
    let raised = growth_raised_at(&d, &mut j, &clock, &memory, 0..=60, |hour| {
        if hour < 31 {
            32 * MB
        } else if hour < 56 {
            64 * MB
        } else {
            128 * MB
        }
    })
    .await;
    assert_eq!(raised, vec![47, 56]);
}

/// A restart starts the count again: a gateway warm for three days (32 MB) is restarted — a
/// new journal over the same database — and the new process reads ten times that and grows by
/// as much every hour. Nothing is raised in its first 47 hours (no sample of the old process,
/// and none of its own first day, is a base); at its 47th it is.
#[tokio::test]
async fn a_restart_starts_the_count_of_a_days_growth_again() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let memory = Arc::new(AtomicU64::new(0));
    let mut before = set_memory_journal(&d, &clock, &memory, u64::MAX);
    let raised = growth_raised_at(&d, &mut before, &clock, &memory, 0..=71, |_| 32 * MB).await;
    assert_eq!(raised, Vec::<i64>::new(), "precondition: flat");
    drop(before);
    let mut after = set_memory_journal(&d, &clock, &memory, u64::MAX);
    let raised = growth_raised_at(&d, &mut after, &clock, &memory, 0..=50, |hour| {
        (u64::try_from(hour).unwrap() + 1) * 320 * MB
    })
    .await;
    assert_eq!(raised, vec![47]);
}

/// The limit in megabytes does not wait for the warm-up: over it in the first hour after a
/// start is raised at once — and is no growth.
#[tokio::test]
async fn memory_over_its_limit_is_raised_in_the_first_hour_after_a_start() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let memory = Arc::new(AtomicU64::new(21 * MB));
    let mut j = set_memory_journal(&d, &clock, &memory, 64 * MB);
    j.tick().await.unwrap();
    assert!(
        of_kind(&rows(&d.main).await, p::KIND_MEMORY_HIGH).is_empty(),
        "under its limit"
    );
    clock.advance(Duration::minutes(30));
    memory.store(100 * MB, Ordering::SeqCst);
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(of_kind(&r, p::KIND_MEMORY_HIGH).len(), 1, "{r:#?}");
    assert!(of_kind(&r, p::KIND_MEMORY_GROWTH).is_empty(), "{r:#?}");
}

/// `/proc` has exactly zero bytes free: below a 1-byte minimum, not below a 0-byte one.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_disk_is_low_only_below_its_minimum() {
    let d = db().await;
    let at_zero = PathBuf::from("/proc/self/status");
    assert_eq!(
        prro::telemetry::sysinfo::volume(&at_zero).1,
        Some(0),
        "precondition"
    );
    let extra = |min: u64| Extra {
        db_path: at_zero.clone(),
        disk_free_min_bytes: min,
        ..quiet_extra(d.dir.path())
    };
    let mut j =
        Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now())).with_extra(extra(0));
    j.tick().await.unwrap();
    assert!(of_kind(&rows(&d.main).await, p::KIND_DISK_LOW).is_empty());
    let mut j =
        Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now())).with_extra(extra(1));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    let low = of_kind(&r, p::KIND_DISK_LOW);
    assert_eq!(low.len(), 1, "{r:#?}");
    assert_eq!(low[0].class(), ProblemClass::Environment);
}

/// `db_max_gb = 2`: a database of exactly 2 GiB is not a problem, one byte more is (sparse
/// files: nothing is written).
#[tokio::test]
async fn a_database_over_its_limit_in_gigabytes_is_a_problem_and_one_at_it_is_not() {
    let d = db().await;
    let big = d.dir.path().join("big.db");
    let file = std::fs::File::create(&big).unwrap();
    file.set_len(2 * GIB).unwrap();
    let cfg = config(d.dir.path(), &big, "db_max_gb = 2\ndisk_free_min_gb = 0\n");
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()))
        .with_extra(Extra::from_cfg(&cfg));
    j.tick().await.unwrap();
    assert!(of_kind(&rows(&d.main).await, p::KIND_DB_LARGE).is_empty());
    file.set_len(2 * GIB + 1).unwrap();
    j.tick().await.unwrap();
    assert_eq!(of_kind(&rows(&d.main).await, p::KIND_DB_LARGE).len(), 1);
}

/// `memory_mb = 1024` (the default) is a gigabyte: a test process of tens of megabytes is far
/// under it (a limit read as bytes or kilobytes would not be).
#[tokio::test]
async fn a_memory_limit_is_read_in_megabytes() {
    let d = db().await;
    let cfg = config(
        d.dir.path(),
        &d.dir.path().join("main.db"),
        "memory_mb = 1024\ndisk_free_min_gb = 0\n",
    );
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()))
        .with_extra(Extra::from_cfg(&cfg));
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert!(of_kind(&r, p::KIND_MEMORY_HIGH).is_empty(), "{r:#?}");
}

/// `disk_free_min_gb = N` with N GB more than is free (and N MB far less): the disk is low.
#[tokio::test]
async fn a_free_space_minimum_is_read_in_gigabytes() {
    let d = db().await;
    let main_path = d.dir.path().join("main.db");
    let free = prro::telemetry::sysinfo::volume(&main_path)
        .1
        .expect("free space");
    let n = free / GIB + 2;
    let cfg = config(
        d.dir.path(),
        &main_path,
        &format!("disk_free_min_gb = {n}\n"),
    );
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()))
        .with_extra(Extra::from_cfg(&cfg));
    j.tick().await.unwrap();
    assert_eq!(
        of_kind(&rows(&d.main).await, p::KIND_DISK_LOW).len(),
        1,
        "{free} bytes free, minimum {n} GB"
    );
}

// ── settings ─────────────────────────────────────────────────────────────────────────────────

#[test]
fn the_journal_settings_say_when_they_were_clamped() {
    assert_eq!(
        ProblemsCfg::default().clamped(),
        (60, 30, 10, 60, false),
        "the defaults are within bounds"
    );
    let base = ProblemsCfg::default;
    let cases = [
        (
            ProblemsCfg {
                interval_seconds: 1,
                ..base()
            },
            (15, 30, 10, 60),
        ),
        (
            ProblemsCfg {
                interval_seconds: 99_999,
                ..base()
            },
            (3600, 30, 10, 60),
        ),
        (
            ProblemsCfg {
                doc_stuck_minutes: 1,
                ..base()
            },
            (60, 5, 10, 60),
        ),
        (
            ProblemsCfg {
                doc_stuck_minutes: 99_999,
                ..base()
            },
            (60, 1440, 10, 60),
        ),
        (
            ProblemsCfg {
                mode_stuck_minutes: 1,
                ..base()
            },
            (60, 30, 2, 60),
        ),
        (
            ProblemsCfg {
                mode_stuck_minutes: 99_999,
                ..base()
            },
            (60, 30, 1440, 60),
        ),
        (
            ProblemsCfg {
                held_minutes: 1,
                ..base()
            },
            (60, 30, 10, 5),
        ),
        (
            ProblemsCfg {
                held_minutes: 99_999,
                ..base()
            },
            (60, 30, 10, 10_080),
        ),
    ];
    for (cfg, (i, d, m, h)) in cases {
        assert_eq!(cfg.clamped(), (i, d, m, h, true), "{cfg:?}");
    }
}

// ── reading the journal ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_journal_row_is_explained_by_its_own_source() {
    for s in Source::ALL {
        assert_eq!(Source::parse(s.as_str()), Some(s));
    }
    assert_eq!(Source::parse("NOPE"), None);
    let d = db().await;
    store::record(
        &d.main,
        &Occurrence {
            source: Source::Dps,
            kind: "STAGE_SEND_REJECTED".into(),
            code: "-5".into(),
            fiscal_number: FN.into(),
            count: 1,
            first_seen_at: "2026-12-01 10:00:00".into(),
            last_seen_at: "2026-12-01 10:00:00".into(),
            document_id: None,
        },
        "v",
    )
    .await
    .unwrap();
    assert_eq!(rows(&d.main).await[0].source(), Some(Source::Dps));
    let lines = report::load(&d.main, None).await.unwrap();
    assert!(
        lines[0].explanation.contains("Ймовірна вада побудови"),
        "a tax-service refusal is explained as one: {}",
        lines[0].explanation
    );
}

// ── the refusal tally ────────────────────────────────────────────────────────────────────────

#[test]
fn past_its_capacity_the_refusal_tally_counts_new_pairs_under_one_overflow_key() {
    for i in 0..tally::MAX_KEYS {
        tally::record_refusal(FN, &format!("CODE_{i}"));
    }
    let overflow = || {
        tally::totals()
            .get(&(String::new(), tally::OVERFLOW_CODE.to_string()))
            .copied()
    };
    assert_eq!(tally::totals().len(), tally::MAX_KEYS);
    assert_eq!(overflow(), None);
    tally::record_refusal(FN, "ONE_MORE");
    assert_eq!(overflow(), Some(1));
    tally::record_refusal(FN, "TWO_MORE");
    assert_eq!(overflow(), Some(2));
    assert!(!tally::totals().contains_key(&(FN.to_string(), "ONE_MORE".to_string())));
    // A pair already counted keeps counting under its own key.
    tally::record_refusal(FN, "CODE_5");
    assert_eq!(
        tally::totals()
            .get(&(FN.to_string(), "CODE_5".to_string()))
            .copied(),
        Some(2)
    );
    assert_eq!(overflow(), Some(2));
}

// ── the key end date the report carries ──────────────────────────────────────────────────────

struct DatedKeys;

#[async_trait]
impl OperatorKeyLoader for DatedKeys {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = common::det_signing_ctx_for(operator_id);
        let ends = match operator_id {
            "PRIMARY_A" => Some("2027-03-01T00:00:00Z"),
            "ADDITIONAL_A" => Some("2027-01-15T00:00:00Z"),
            _ => None,
        };
        if let Some(end) = ends {
            ctx.session = SigningSession::new_for_test_valid_until(
                operator_id.to_string(),
                [7u8; 32],
                vec![],
                DateTime::parse_from_rfc3339(end)
                    .unwrap()
                    .with_timezone(&Utc),
            );
        }
        Ok(ctx)
    }
}

#[tokio::test]
async fn the_soonest_key_end_of_a_register_counts_every_loaded_cashier() {
    let dir = tempfile::tempdir().unwrap();
    let main = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .unwrap();
    let secure = prro::db::open_secure_pool(&dir.path().join("secure.db"))
        .await
        .unwrap();
    register(&main, FN).await;
    register(&main, FN2).await;
    for (operator_id, fiscal_number) in
        [("PRIMARY_A", FN), ("ADDITIONAL_A", FN), ("UNDATED_B", FN2)]
    {
        operators::insert(
            &secure,
            &NewOperator {
                operator_id: operator_id.into(),
                fiscal_number: fiscal_number.into(),
                name: "Касир".into(),
                key_path: "/tmp/k.dat".into(),
                key_pass_enc: Coding::encode(b"pw").unwrap(),
            },
        )
        .await
        .unwrap();
    }
    let dps: Arc<dyn DpsChannel> = Arc::new(common::StubDpsChannel::with_queue(vec![]));
    let registry = BindingsRegistry::build_from_db(&secure, &main, dps, &DatedKeys)
        .await
        .unwrap();
    assert_eq!(
        registry.get(FN).unwrap().soonest_key_expiry(),
        Some(
            DateTime::parse_from_rfc3339("2027-01-15T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        ),
        "the additional cashier's key ends first"
    );
    assert_eq!(
        registry.get(FN2).unwrap().soonest_key_expiry(),
        None,
        "no loaded key carries an end date"
    );
}
