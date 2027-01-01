//! Does the tax service still hold this register (`services::registration_check`, bd
//! `PRRO_GATE-6ax5`): a `-13` begins a suspicion that moves no mode, `registered` ends it, and no
//! number of `-13` finishes the register — a person does; the loop, a wish filed by any refused
//! call, and a person's button ask the same question. What a suspected register may do meanwhile:
//! `tests/not_registered_*.rs`. And the automatic offline entry's number of codes
//! (`PRRO_GATE-66oy`).
//!
//! The tax service is the drain tests' stub behind [`Book`], which answers `infoRro` and refuses
//! chosen calls with a code. Time: [`Asker::after`] moves the loop's clock and the rows of the
//! readings together.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use drain_stop_common::*;
use prro::config::AppConfig;
use prro::db::models::enums::{FiscalMode, Protocol};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::registration_loop::{pass, Memory};
use prro::runtime::supervisor::{
    auto_z_tick_for_testing, convergence_tick_for_testing, drain_tick_for_testing,
    probe_tick_for_testing, HeldProbeLoopForTesting,
};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    scripted_raw_observation, CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse,
    RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::{AuthorizationKind, DpsError};
use prro::transports::dps::raw_reply::RawSendObservation;
use sqlx::SqlitePool;
use tokio::sync::watch;

/// The second register of the gateway with several.
const OTHER: &str = "4000005552";
/// The schedule by default.
const EVERY: Duration = Duration::from_secs(21_600);
const MINUTE: Duration = Duration::from_secs(60);

// ─── the tax service's book of registers ──────────────────────────────────────

#[derive(Clone, Copy)]
enum Info {
    Holds,
    Code(i32),
    NoLink,
    /// The answer never comes.
    Hangs,
}

struct Book {
    tax: Arc<TaxService>,
    /// What `infoRro` answers about each register; not listed — it holds it.
    info: Mutex<HashMap<String, Info>>,
    /// The other calls refused, with the code.
    refused: Mutex<HashMap<&'static str, i32>>,
    /// The registers `infoRro` was asked about, in order.
    asked: Mutex<Vec<String>>,
}

impl Book {
    fn says(&self, fiscal_number: &str, info: Info) {
        self.info
            .lock()
            .unwrap()
            .insert(fiscal_number.to_string(), info);
    }
    fn refuse(&self, call: &'static str, code: i32) {
        self.refused.lock().unwrap().insert(call, code);
    }
    fn refuse_nothing(&self) {
        self.refused.lock().unwrap().clear();
    }
    fn code_for(&self, call: &str) -> Option<i32> {
        self.refused.lock().unwrap().get(call).copied()
    }
    fn asked_about(&self, fiscal_number: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|f| *f == fiscal_number).count()
    }
}

/// A `CheckResponse` with this status, read by production's own decoder.
fn wire(code: i32) -> (Result<CheckAck, DpsError>, RawSendObservation) {
    scripted_raw_observation(prro::transports::dps::gen::CheckResponse {
        id: String::new(),
        status: code,
        id_sign: Vec::new(),
        data_sign: Vec::new(),
        error_message: "stub".into(),
    })
}

fn refusal(code: i32) -> DpsError {
    match code {
        -13 | -14 => DpsError::Authorization {
            code,
            kind: AuthorizationKind::FiscalNumberNotRegistered,
            message: "stub".into(),
        },
        code => DpsError::Server {
            code,
            message: "stub".into(),
        },
    }
}

#[async_trait]
impl DpsChannel for Book {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.send_chk_observed(envelope).await.0
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        match self.code_for("send") {
            Some(code) => wire(code),
            None => self.tax.send_chk_observed(envelope).await,
        }
    }
    async fn last_chk(&self, sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        match self.code_for("lastChk") {
            Some(code) => wire(code).0,
            None => self.tax.last_chk(sign).await,
        }
    }
    async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.tax.ping(envelope).await
    }
    async fn status_rro(&self, sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        match self.code_for("statusRro") {
            Some(code) => Err(refusal(code)),
            None => self.tax.status_rro(sign).await,
        }
    }
    async fn info_rro(&self, sign: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        // The question names its register in its signed content.
        let content = prro_crypto::cms::signed_data::extract_econtent(&sign.0).expect("a CMS");
        let fiscal_number = String::from_utf8(content).unwrap();
        let says = self.info.lock().unwrap().get(&fiscal_number).copied();
        self.asked.lock().unwrap().push(fiscal_number);
        match says.unwrap_or(Info::Holds) {
            Info::Holds => Ok(RroInfo {
                status_rro: 1,
                open_shift: true,
                online: true,
                last_signer: "stub".into(),
                name: "stub".into(),
                name_to: "stub".into(),
                addr: "stub".into(),
                single_tax: false,
                offline_allowed: true,
                add_num: 0,
                pn: String::new(),
                operators: Vec::new(),
                tins: String::new(),
                lnum: 1,
                name_pay: String::new(),
            }),
            Info::Code(code) => Err(refusal(code)),
            Info::NoLink => Err(DpsError::Transport("stub: no link".into())),
            Info::Hangs => std::future::pending().await,
        }
    }
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        match self.code_for("codes") {
            Some(code) => Err(wire(code).0.expect_err("a refusal")),
            None => self.tax.ask_offline_codes(envelope).await,
        }
    }
}

struct Loader;
#[async_trait]
impl OperatorKeyLoader for Loader {
    async fn load(
        &self,
        operator_id: &str,
        _: &Path,
        _: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(signing_ctx_for(operator_id))
    }
}

// ─── the gateway over it ──────────────────────────────────────────────────────

async fn behind(g: &mut Gateway, book: &Arc<Book>) {
    let dps: Arc<dyn DpsChannel> = book.clone();
    let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
        .await
        .expect("build_from_db");
    g.registry = Arc::new(registry);
    g.wp = Arc::new(InlineWritePath::new(g.app.clone(), g.registry.clone()));
}

/// A register with its shift opened online.
async fn register() -> (Gateway, Arc<Book>) {
    let mut g = gateway(Seam::Closed).await;
    let book = Arc::new(Book {
        tax: g.tax.clone(),
        info: Mutex::default(),
        refused: Mutex::default(),
        asked: Mutex::default(),
    });
    behind(&mut g, &book).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    (g, book)
}

/// The registration loop: its memory and its clock.
struct Asker {
    memory: Memory,
    now: Instant,
}

impl Asker {
    fn new() -> Self {
        Self {
            memory: Memory::default(),
            now: Instant::now(),
        }
    }

    /// `secs` pass, on the loop's clock and in the rows of the readings; then one look of the loop
    /// over every register of the gateway.
    async fn after(&mut self, g: &Gateway, secs: u64) {
        readings_age(g.app.db(), secs).await;
        self.now += Duration::from_secs(secs);
        let mut fns: Vec<String> = g.registry.fns().map(str::to_string).collect();
        fns.sort();
        let (_keep, mut shutdown) = watch::channel(false);
        pass(
            &g.app,
            &g.registry,
            &fns,
            EVERY,
            &mut self.memory,
            self.now,
            &mut shutdown,
        )
        .await;
    }
}

/// Every reading recorded so far was `secs` seconds earlier.
async fn readings_age(pool: &SqlitePool, secs: u64) {
    sqlx::query(
        "UPDATE audit_log SET created_at = datetime(created_at, ?) \
         WHERE event_type LIKE 'REGISTRATION_CHECK_%'",
    )
    .bind(format!("-{secs} seconds"))
    .execute(pool)
    .await
    .unwrap();
}

/// `n` minutes of every supervisor loop that delivers.
async fn minutes(g: &Gateway, n: usize) {
    let fns = [FN.to_string()];
    let mut held = HeldProbeLoopForTesting::default();
    for _ in 0..n {
        g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
        held.advance(MINUTE);
        let_the_window_pass(g.app.db()).await;
        probe_tick_for_testing(&g.app, &g.registry, &fns).await;
        drain_tick_for_testing(&g.app, &g.registry, &fns).await;
        held.tick(&g.app, &g.registry, &fns).await;
        convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    }
}

async fn mode_of(g: &Gateway, fiscal_number: &str) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(fiscal_number)
        .fetch_one(g.app.db())
        .await
        .unwrap()
}

/// The status's reasons for attention, without the two the fixture always has.
async fn attention(g: &Gateway) -> Vec<String> {
    let status = prro::runtime::ingress::server::build_status(g.app.db(), FN, None)
        .await
        .unwrap();
    let fixture = ["NO_SIGNING_KEY", "NO_OFFLINE_CODES", "HEADER_INCOMPLETE"];
    let reasons = status.attention.into_iter().map(|r| r.to_string());
    reasons.filter(|r| !fixture.contains(&r.as_str())).collect()
}

/// The audit rows written after `mark`, oldest first.
async fn rows_since(g: &Gateway, mark: i64) -> Vec<String> {
    let rows = audit_since(g.app.db(), mark).await;
    rows.into_iter().map(|(e, s)| format!("{e}/{s}")).collect()
}

async fn clean(g: &Gateway) {
    prro::db::invariant_scan::assert_clean(g.app.db()).await;
}

async fn answer(g: &Gateway, command: &str, idem: &str) -> (u16, String) {
    let payload = if command == "SELL" {
        CASH_SALE
    } else {
        NO_GOODS
    };
    let answer = drive(g, CASHIER_A, command, idem, payload).await;
    (answer.status, answer.code)
}

fn told(status: u16, code: &str) -> (u16, String) {
    (status, code.to_string())
}

async fn press(g: &Gateway, action: ActionRequest) -> ActionReport {
    let command = action.command();
    let result = runner(g)
        .run_in_service(action.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!(
        "TRACE {command} EXIT {} {:?} {:?}",
        report.exit_code, report.stdout, report.stderr
    );
    report
}

fn check_registration() -> ActionRequest {
    ActionRequest::CheckRegistration {
        fiscal_number: FN.into(),
    }
}

/// A person's "the register is finished".
fn deregister() -> ActionRequest {
    ActionRequest::Deregister {
        fiscal_number: FN.into(),
        i_am_sure: true,
    }
}

/// How long until a person may finish the register; `None` — no suspicion.
async fn confirm_in(g: &Gateway) -> Option<i64> {
    prro::services::registration_check::person_may_confirm_in_secs(g.app.db(), FN)
        .await
        .unwrap()
}

/// What version 0.2.5 did at the first "not registered": `BLOCKED`, under the suspicion's own row.
async fn blocked_by_older_version(g: &Gateway) {
    put_in_mode(g, "BLOCKED").await;
    let row = sqlx::query(
        "UPDATE audit_log SET event_payload_json = json_set(event_payload_json, '$.mode_after', 'BLOCKED') \
         WHERE event_type = 'REGISTRATION_NOT_CONFIRMED'",
    )
    .execute(g.app.db())
    .await
    .unwrap();
    assert_eq!(row.rows_affected(), 1, "fixture: one suspicion");
}

fn words(report: &ActionReport) -> String {
    format!("{:?}{:?}", report.stdout, report.stderr)
}

const FIRST: [&str; 2] = [
    "REGISTRATION_CHECK_NOT_REGISTERED/WARNING",
    "REGISTRATION_NOT_CONFIRMED/ERROR",
];
const AGAIN: [&str; 1] = ["REGISTRATION_CHECK_NOT_REGISTERED/WARNING"];

// ─── the verdict ──────────────────────────────────────────────────────────────

/// One wrong "not registered": the register stays `ONLINE` and issues nothing online; the next answer
/// ends the suspicion, the tip is compared with the tax service's before it sells, and it sells.
#[tokio::test]
async fn a_glitch_blocks_and_the_next_answer_lets_the_register_sell_again() {
    let (g, book) = register().await;
    let pool = g.app.db();
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    assert_eq!(node_mode(pool).await, "ONLINE", "asked at the start");
    assert_eq!(book.asked_about(FN), 1);
    asker.after(&g, 21_599).await;
    assert_eq!(book.asked_about(FN), 1, "not before the schedule");

    book.says(FN, Info::Code(-13));
    let mark = audit_mark(pool).await;
    asker.after(&g, 1).await;
    assert_eq!(rows_since(&g, mark).await, FIRST);
    assert_eq!(node_mode(pool).await, "ONLINE", "no mode is moved");
    assert_eq!(attention(&g).await, ["REGISTRATION_NOT_CONFIRMED"]);
    assert_eq!(answer(&g, "SELL", "a").await, told(503, "NODE_BLOCKED"));

    book.says(FN, Info::Holds);
    let (mark, looked) = (audit_mark(pool).await, g.tax.last_chks());
    asker.after(&g, 599).await;
    assert_eq!(book.asked_about(FN), 2, "every ten minutes while suspected");
    asker.after(&g, 1).await;
    let rows = rows_since(&g, mark).await;
    assert_eq!(rows[0], "REGISTRATION_CHECK_REGISTERED/INFO", "{rows:?}");
    let lifted = rows.iter().any(|r| r.contains("BLOCK_LIFTED"));
    assert!(!lifted, "there was no block: {rows:?}");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(g.tax.last_chks(), looked + 1, "the tip guard looked");
    assert!(attention(&g).await.is_empty());
    issue_online(&g, CASHIER_A, "SELL", "b", CASH_SALE).await;
    asker.after(&g, 600).await;
    assert_eq!(book.asked_about(FN), 3, "the schedule again");
    clean(&g).await;
}

/// A suspected register with no current shift (its refused opening was undone): a sale is told the
/// suspicion's refusal, a Z that there is no shift — `422`, its key spent. No document is made; what is
/// told first is bd `PRRO_GATE-7yp9`. Once the register is known again, the Z is told the same.
#[tokio::test]
async fn a_z_with_no_shift_on_a_blocked_register_is_told_there_is_no_shift() {
    let (g, book) = register().await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "Z_REPORT", "close", NO_GOODS).await;
    let mut asker = Asker::new();
    asker.after(&g, 0).await;

    book.refuse("send", -13);
    book.says(FN, Info::Code(-13));
    let open = answer(&g, "SHIFT_OPEN", "open-2").await;
    assert_eq!(open, told(422, "FISCAL_REJECTED"));
    asker.after(&g, 30).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(attention(&g).await, ["REGISTRATION_NOT_CONFIRMED"]);
    assert_eq!(projection(pool).await, ("CLOSED".to_string(), None));

    let count = "SELECT COUNT(*) FROM fiscal_documents";
    let documents: i64 = sqlx::query_scalar(count).fetch_one(pool).await.unwrap();
    assert_eq!(answer(&g, "SELL", "a").await, told(503, "NODE_BLOCKED"));
    let no_shift = told(422, "NO_OPEN_SHIFT");
    assert_eq!(answer(&g, "Z_REPORT", "z").await, no_shift);
    let repeat = answer(&g, "Z_REPORT", "z").await;
    assert_eq!(repeat, told(422, "INBOX_REJECTED"));
    let now: i64 = sqlx::query_scalar(count).fetch_one(pool).await.unwrap();
    assert_eq!(now, documents, "no document of any of them");
    assert_eq!(node_mode(pool).await, "ONLINE");

    book.refuse_nothing();
    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(answer(&g, "Z_REPORT", "z-2").await, no_shift);
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open-3", NO_GOODS).await;
    clean(&g).await;
}

/// The gap is an hour from the first answer, counted on the ledger's rows: at 59 minutes a person's
/// deregistration is refused and asks nothing, at 61 it finishes the register. A check alone never
/// does, and nobody shortens the hour.
#[tokio::test]
async fn fifty_nine_minutes_do_not_finish_the_register_and_sixty_one_do() {
    let (g, book) = register().await;
    let pool = g.app.db();
    book.says(FN, Info::Code(-13));
    let mark = audit_mark(pool).await;
    for _ in 0..5 {
        let report = press(&g, check_registration()).await;
        assert_eq!(report.exit_code, 65);
        assert!(words(&report).contains("ADMIN_CHECK_REGISTRATION NOT_CONFIRMED"));
    }
    let blocks = rows_since(&g, mark).await;
    let blocks = blocks.iter().filter(|r| **r == FIRST[1]).count();
    assert_eq!(blocks, 1, "said once");
    readings_age(pool, 59 * 60).await;
    let asked = book.asked_about(FN);
    let report = press(&g, deregister()).await;
    assert_eq!(report.exit_code, 65);
    let said = words(&report);
    assert!(said.contains("DEREGISTRATION_TOO_EARLY"), "{said}");
    assert_eq!(book.asked_about(FN), asked, "too early: nothing is asked");
    assert_eq!(node_mode(pool).await, "ONLINE", "59 minutes");
    readings_age(pool, 2 * 60).await;
    let report = press(&g, check_registration()).await;
    assert_eq!(report.exit_code, 65);
    assert!(words(&report).contains("ADMIN_CHECK_REGISTRATION NOT_CONFIRMED"));
    assert!(words(&report).contains("confirm_in_secs=0"), "{report:?}");
    assert_eq!(node_mode(pool).await, "ONLINE", "61 minutes: a check only");
    let report = press(&g, deregister()).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(node_mode(pool).await, "DEREGISTERED", "61 minutes");
    let rows = audit_rows(pool, "REGISTER_DEREGISTERED").await;
    assert_eq!(rows.len(), 1);
    let grounds = rows[0].1["readings"].as_array().unwrap();
    assert_eq!(grounds.len(), 7, "every standing answer: {rows:?}");
    assert!(grounds.iter().all(|r| r["code"] == -13));

    // Finished: the action is refused, the tax service is not asked, the status says the end only.
    let asked = book.asked_about(FN);
    let report = press(&g, check_registration()).await;
    assert_eq!(report.exit_code, 65);
    assert!(words(&report).contains("REGISTER_DEREGISTERED"));
    assert_eq!(book.asked_about(FN), asked);
    assert_eq!(attention(&g).await, ["REGISTER_DEREGISTERED"]);
    clean(&g).await;
}

/// «Зняти касу з обліку назавжди» on the maintenance page, as a person presses it: the register's number
/// typed, then the confirmation page's own button. Each refusal says in plain words why, and that the
/// register was not finished; the register's mode stays.
#[tokio::test]
async fn the_page_says_in_plain_words_why_a_register_was_not_finished() {
    use admin_ui_common::{post, send, visible_text};
    let (g, book) = register().await;
    let pool = g.app.db();
    let router = admin_router(&g, runner(&g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia/deregister");
    let refused_over = |why: &'static str| {
        let (router, cookie, csrf, path) = (&router, &cookie, &csrf, &path);
        async move {
            let typed = [("csrf", csrf.as_str()), ("typed_number", FN)];
            let asked = send(router, post(path, Some(cookie), &typed)).await;
            assert_eq!(asked.status.as_u16(), 200, "{why}: the confirmation");
            let said = visible_text(&asked.body);
            assert!(said.contains("НАЗАВЖДИ"), "{why}: {said}");
            let token = asked.csrf();
            let sure = [
                ("csrf", token.as_str()),
                ("typed_number", FN),
                ("confirm", "1"),
            ];
            let answer = send(router, post(path, Some(cookie), &sure)).await;
            let said = visible_text(&answer.body);
            assert_eq!(answer.status.as_u16(), 409, "{why}: {said}");
            assert!(said.contains(why), "{why}: {said}");
            assert!(said.contains("Касу з обліку не знято."), "{why}: {said}");
            assert_eq!(node_mode(pool).await, "ONLINE", "{why}");
        }
    };

    refused_over("ДПС не казала, що касу не зареєстровано").await;

    book.says(FN, Info::Code(-13));
    press(&g, check_registration()).await;
    readings_age(pool, 20 * 60).await;
    refused_over("Повторіть через 40 хв.").await;

    readings_age(pool, 41 * 60).await;
    book.says(FN, Info::NoLink);
    refused_over("ДПС зараз не відповіла, чи зареєстровано касу").await;

    book.says(FN, Info::Holds);
    refused_over("ДПС щойно підтвердила: касу зареєстровано.").await;

    let finished = audit_rows(pool, "REGISTER_DEREGISTERED").await;
    assert!(finished.is_empty(), "{finished:?}");
    clean(&g).await;
}

/// `prro admin deregister` refused: the command's own sentence says why, each refusal its own — and how
/// long to wait.
#[tokio::test]
async fn the_command_says_why_a_register_was_not_finished() {
    let (g, book) = register().await;
    let pool = g.app.db();
    let refused = |exit_code: i32, why: &'static str| {
        let g = &g;
        async move {
            let report = press(g, deregister()).await;
            assert_eq!(report.exit_code, exit_code, "{why}: {report:?}");
            let said = report.stderr.join("\n");
            assert!(said.contains(why), "{why}: {said}");
            assert_eq!(node_mode(g.app.db()).await, "ONLINE", "{why}");
            said
        }
    };
    refused(65, "there is nothing to confirm").await;

    book.says(FN, Info::Code(-13));
    press(&g, check_registration()).await;
    readings_age(pool, 20 * 60).await;
    let said = refused(65, "the tax service's faults pass by themselves; wait ").await;
    let (_, after) = said.split_once("; wait ").unwrap();
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    let wait: i64 = digits.parse().unwrap();
    assert!((2_340..=2_400).contains(&wait), "{said}");

    readings_age(pool, 41 * 60).await;
    book.says(FN, Info::NoLink);
    refused(75, "the tax service could not be asked now").await;

    book.says(FN, Info::Holds);
    refused(65, "the tax service says the register IS registered").await;
    clean(&g).await;
}

/// The loop by itself: "not registered" every ten minutes for an hour, and again two hours later. It
/// is one more reading each time; nobody is finished.
#[tokio::test]
async fn the_loop_finishes_a_register_after_an_hour_of_the_same_answer() {
    let (g, book) = register().await;
    book.says(FN, Info::Code(-13));
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    for tenth in 1..=5 {
        asker.after(&g, 600).await;
        assert_eq!(node_mode(g.app.db()).await, "ONLINE", "{tenth}0 minutes");
    }
    asker.after(&g, 600).await;
    asker.after(&g, 7_200).await;
    assert_eq!(book.asked_about(FN), 8);
    assert_eq!(node_mode(g.app.db()).await, "ONLINE", "three hours");
    assert_eq!(attention(&g).await, ["REGISTRATION_NOT_CONFIRMED"]);
    let finished = audit_rows(g.app.db(), "REGISTER_DEREGISTERED").await;
    assert!(finished.is_empty(), "{finished:?}");
    clean(&g).await;
}

/// No answer, another code, `-14` included: nothing is concluded — neither a suspicion begun nor one
/// ended nor one confirmed. "Registered" between two "not registered" starts the hour anew.
#[tokio::test]
async fn an_answer_that_says_nothing_changes_nothing() {
    let nothing = [
        Info::NoLink,
        Info::Code(-14),
        Info::Code(-3),
        Info::Code(-12),
    ];
    let (g, book) = register().await;
    let pool = g.app.db();
    let mut asker = Asker::new();
    let mark = audit_mark(pool).await;
    for info in nothing {
        book.says(FN, info);
        asker.after(&g, 21_600).await;
        assert_eq!(node_mode(pool).await, "ONLINE", "no suspicion begun");
    }
    let silent = "REGISTRATION_CHECK_SAYS_NOTHING/INFO";
    assert_eq!(rows_since(&g, mark).await, [silent; 4]);
    assert!(attention(&g).await.is_empty());

    book.says(FN, Info::Code(-13));
    asker.after(&g, 21_600).await;
    let suspected = ["REGISTRATION_NOT_CONFIRMED"];
    assert_eq!(attention(&g).await, suspected);
    for info in nothing {
        book.says(FN, info);
        asker.after(&g, 1_200).await;
        assert_eq!(attention(&g).await, suspected, "80 minutes of nothing");
    }
    let report = press(&g, check_registration()).await;
    assert_eq!(report.exit_code, 75, "{report:?}");
    assert!(words(&report).contains("NO_ANSWER"));

    // The hour starts anew after "registered".
    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    assert!(attention(&g).await.is_empty());
    book.says(FN, Info::Code(-13));
    asker.after(&g, 21_600).await;
    let left = confirm_in(&g).await.unwrap();
    assert!(
        (3_590..=3_600).contains(&left),
        "a first answer again: {left}"
    );
    // Nothing between the two does not take the first one back.
    book.says(FN, Info::NoLink);
    asker.after(&g, 1_800).await;
    book.says(FN, Info::Code(-13));
    asker.after(&g, 1_860).await;
    assert_eq!(confirm_in(&g).await, Some(0), "61 minutes");
    assert_eq!(node_mode(pool).await, "ONLINE");
    clean(&g).await;
}

/// The first answer is on the ledger: a restart between the two loses nothing, and the start asks.
#[tokio::test]
async fn a_restart_between_the_two_answers_forgets_nothing() {
    let (g, book) = register().await;
    book.says(FN, Info::Code(-13));
    Asker::new().after(&g, 0).await;
    let mut g = g.restart().await;
    behind(&mut g, &book).await;
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
    assert_eq!(attention(&g).await[0], "REGISTRATION_NOT_CONFIRMED");
    let mut asker = Asker::new();
    asker.after(&g, 3_660).await;
    assert_eq!(book.asked_about(FN), 2, "the start asks at once");
    assert_eq!(confirm_in(&g).await, Some(0), "counted from before it");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
    clean(&g).await;
}

// ─── several registers ────────────────────────────────────────────────────────

/// A second register on the same gateway, online, its shift closed.
async fn add_another(g: &Gateway) {
    fn_cfg::insert(
        g.app.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: OTHER.into(),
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
        g.app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: "cashier-other".into(),
            fiscal_number: OTHER.into(),
            name: "Cashier".into(),
            key_path: "/tmp/k-other.dat".into(),
            key_pass_enc: Coding::encode(b"secret1").unwrap(),
        },
    )
    .await
    .unwrap();
    prro::runtime::bootstrap::bootstrap_fn_defaults(g.app.db_secure(), OTHER)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't')",
    )
    .bind(OTHER)
    .execute(g.app.db())
    .await
    .unwrap();
}

async fn open_the_other(g: &Gateway) -> (u16, String) {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{OTHER}","command_type":"SHIFT_OPEN","idempotency_key":"o","cashier_id":"cashier-other","department":null,"return_check_number":null,"payload":{NO_GOODS}}}"#
    );
    let answer = handle_command(
        &serde_json::from_str(&body).unwrap(),
        OTHER,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        &*g.wp,
    )
    .await;
    match answer.body {
        IngressBody::Success(done) => (answer.http_status, done.document_state),
        IngressBody::Error(refused) => (answer.http_status, refused.error_code),
        IngressBody::XReport(_) => unreachable!("no X report"),
    }
}

/// One of the gateway's registers is finished by a person; the other works and is asked about as
/// before, the finished one never again.
#[tokio::test]
async fn one_finished_register_leaves_the_others_working_and_checked() {
    let (mut g, book) = register().await;
    add_another(&g).await;
    behind(&mut g, &book).await;
    book.says(FN, Info::Code(-13));
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    let modes = (mode_of(&g, FN).await, mode_of(&g, OTHER).await);
    assert_eq!(modes, ("ONLINE".into(), "ONLINE".into()));
    asker.after(&g, 3_660).await;
    assert_eq!(press(&g, deregister()).await.exit_code, 0);
    let modes = (mode_of(&g, FN).await, mode_of(&g, OTHER).await);
    assert_eq!(modes, ("DEREGISTERED".into(), "ONLINE".into()));
    assert_eq!((book.asked_about(FN), book.asked_about(OTHER)), (3, 1));
    assert_eq!(open_the_other(&g).await, told(200, "ACK"));

    g.app.registration_wishes().ask_out_of_turn(FN);
    asker.after(&g, 21_600).await;
    asker.after(&g, 21_600).await;
    assert_eq!(
        (book.asked_about(FN), book.asked_about(OTHER)),
        (3, 3),
        "the finished one never, the other on schedule"
    );
    assert_eq!(mode_of(&g, OTHER).await, "ONLINE");
    clean(&g).await;
}

/// A shutdown ends a pass whose question hangs, with nothing written; a raised one asks nothing.
#[tokio::test]
async fn a_shutdown_ends_the_question_and_writes_nothing() {
    let (g, book) = register().await;
    book.says(FN, Info::Hangs);
    let (stop, mut shutdown) = watch::channel(false);
    let mark = audit_mark(g.app.db()).await;
    let fns = [FN.to_string()];
    let mut memory = Memory::default();
    let raise = async {
        while book.asked_about(FN) == 0 {
            tokio::task::yield_now().await;
        }
        stop.send(true).unwrap();
    };
    let now = Instant::now();
    let looking = pass(
        &g.app,
        &g.registry,
        &fns,
        EVERY,
        &mut memory,
        now,
        &mut shutdown,
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(looking, raise);
    })
    .await
    .expect("the pass ends with the shutdown");
    let mut memory = Memory::default();
    pass(
        &g.app,
        &g.registry,
        &fns,
        EVERY,
        &mut memory,
        now,
        &mut shutdown,
    )
    .await;
    assert_eq!(book.asked_about(FN), 1, "nothing asked after it");
    assert!(rows_since(&g, mark).await.is_empty());
}

// ─── a suspicion over a stop; the refusals; the lift ──────────────────────────

fn ruling(reservation_id: &str, resolution: &str) -> ActionRequest {
    ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: reservation_id.into(),
        resolution: resolution.into(),
        accepted_fiscal_number: (resolution == "accepted").then(|| "12345".to_string()),
        mac_seed: None,
    }
}

/// The four actions that rule on a document or let a stopped register go on.
fn actions_that_wait(reservation_id: &str) -> Vec<ActionRequest> {
    let mut actions: Vec<ActionRequest> = [
        "accepted",
        "not-accepted",
        "not-accepted-offline",
        "not-accepted-offline-deliver-rest",
    ]
    .iter()
    .map(|resolution| ruling(reservation_id, resolution))
    .collect();
    actions.push(ActionRequest::ResetStopMode {
        fiscal_number: FN.into(),
        reason: "test".into(),
    });
    actions.push(ActionRequest::ResumeDelivery {
        fiscal_number: FN.into(),
    });
    actions.push(ActionRequest::RetryDelivery {
        fiscal_number: FN.into(),
    });
    actions
}

async fn they_wait(g: &Gateway, reservation_id: &str) {
    let before = ledger(g.app.db()).await;
    let wire = (g.tax.sends(), g.tax.last_chks());
    for action in actions_that_wait(reservation_id) {
        let command = action.command();
        let report = press(g, action).await;
        assert_eq!(report.exit_code, 75, "{command}");
        assert!(
            words(&report).contains("REGISTRATION_NOT_CONFIRMED"),
            "{command}: {report:?}"
        );
    }
    assert_eq!(ledger(g.app.db()).await, before, "nothing is changed");
    assert_eq!((g.tax.sends(), g.tax.last_chks()), wire, "nothing is asked");
}

/// A register stopped over a lost answer: the suspicion writes its row once, moves nothing, and holds
/// every ruling; "registered" ends it, the stop stays, and the held document is settled as ever.
#[tokio::test]
async fn a_suspicion_over_a_stop_moves_nothing_and_holds_the_rulings() {
    let (g, book) = register().await;
    let pool = g.app.db();
    g.tax.lose_answer_in(0);
    g.tax.last_chk_down(true);
    let sale = answer(&g, "SELL", "sale").await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: {sale:?}");
    let reservation: String = sqlx::query_scalar(
        "SELECT lower(hex(reservation_id)) FROM delivery_reservation WHERE fiscal_number = ? \
         AND apply_state != 'APPLIED'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();

    book.says(FN, Info::Code(-13));
    let mark = audit_mark(pool).await;
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    asker.after(&g, 600).await;
    assert_eq!(
        rows_since(&g, mark).await,
        [
            AGAIN[0],
            "REGISTRATION_NOT_CONFIRMED_OVER_STOP/ERROR",
            AGAIN[0]
        ]
    );
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let shown = attention(&g).await;
    assert_eq!(shown[0], "REGISTRATION_NOT_CONFIRMED", "{shown:?}");
    assert!(shown.len() > 1, "beside the stop's own reason: {shown:?}");
    they_wait(&g, &reservation).await;

    book.says(FN, Info::Holds);
    let mark = audit_mark(pool).await;
    asker.after(&g, 600).await;
    assert_eq!(
        rows_since(&g, mark).await,
        ["REGISTRATION_CHECK_REGISTERED/INFO"],
        "there was no block to lift"
    );
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let shown = attention(&g).await;
    assert!(
        !shown.contains(&"REGISTRATION_NOT_CONFIRMED".into()),
        "{shown:?}"
    );
    g.tax.last_chk_down(false);
    minutes(&g, 1).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(doc_state(pool, "sale").await, "ACK");
    clean(&g).await;
}

/// The verdict rules from a stop as well: the second answer moves nothing, a person finishes the
/// register.
#[tokio::test]
async fn a_stopped_register_is_finished_by_the_second_answer() {
    let (g, book) = register().await;
    g.tax.lose_answer_in(0);
    g.tax.last_chk_down(true);
    answer(&g, "SELL", "sale").await;
    assert_eq!(node_mode(g.app.db()).await, "STOP_MODE", "fixture");
    book.says(FN, Info::Code(-13));
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    asker.after(&g, 3_660).await;
    assert_eq!(node_mode(g.app.db()).await, "STOP_MODE");
    assert_eq!(press(&g, deregister()).await.exit_code, 0);
    assert_eq!(node_mode(g.app.db()).await, "DEREGISTERED");
    clean(&g).await;
}

/// A register version 0.2.5 blocked while it sold offline over a document whose delivery is not
/// settled (an interrupted drain); then "registered": it goes to the stop that document belongs to,
/// never back to selling, and the service settles it from there. Until then the rulings wait.
#[tokio::test]
async fn a_block_lifted_over_an_unsettled_delivery_goes_to_the_stop() {
    let (g, book) = register().await;
    let pool = g.app.db();
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "off-2", CASH_SALE).await;
    link_back(&g).await;
    // The BEGIN is taken and confirmed; the first sale is taken, its answer lost, the link gone.
    g.tax.lose_answer_in(1);
    g.tax.last_chk_down_after(Some(1));
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    minutes(&g, 1).await;
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture: interrupted");
    issue(&g, CASHIER_A, "SELL", "off-3", CASH_SALE).await;
    assert_eq!(doc_state(pool, "off-1").await, "SENDING", "fixture: held");

    book.says(FN, Info::Code(-13));
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    assert_eq!(
        node_mode(pool).await,
        "OFFLINE",
        "a suspicion moves nothing"
    );
    they_wait(&g, &pending_reservation_hex(pool).await).await;
    blocked_by_older_version(&g).await;
    assert_eq!(answer(&g, "SELL", "off-4").await, told(503, "NODE_BLOCKED"));

    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "not back to selling");
    let lifted = audit_rows(pool, "REGISTRATION_CONFIRMED_BLOCK_LIFTED").await;
    assert_eq!(lifted.len(), 1);
    assert_eq!(lifted[0].1["mode_after"], "STOP_MODE");

    g.tax.last_chk_down_after(None);
    minutes(&g, 3).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    for idem in ["off-1", "off-2", "off-3"] {
        assert_eq!(doc_state(pool, idem).await, "ACK", "{idem}");
    }
    assert_eq!(session_states(pool).await, ["CLOSED"]);
    g.tax.assert_nothing_registered_twice();
    clean(&g).await;
}

/// The unsettled delivery is not one a register sells offline over: a Z whose answer was lost.
/// Production stops over it, so the register is put to work by hand. The lift stops it all the same.
#[tokio::test]
async fn a_block_lifted_over_a_lost_z_goes_to_the_stop_too() {
    let (g, book) = register().await;
    let pool = g.app.db();
    g.tax.lose_answer_in(0);
    g.tax.last_chk_down(true);
    answer(&g, "Z_REPORT", "z").await;
    assert_eq!(doc_state(pool, "z").await, "SENDING", "fixture: held");
    put_in_mode(&g, "ONLINE").await;

    book.says(FN, Info::Code(-13));
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    blocked_by_older_version(&g).await;

    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "not to selling offline");
    let lifted = audit_rows(pool, "REGISTRATION_CONFIRMED_BLOCK_LIFTED").await;
    assert_eq!(lifted.len(), 1);
    assert_eq!(lifted[0].1["mode_after"], "STOP_MODE");
    let ended = audit_rows(pool, "OFFLINE_DRAIN_INTERRUPT_ENDED").await;
    assert!(ended.is_empty(), "no interrupted drain: {ended:?}");

    g.tax.last_chk_down(false);
    minutes(&g, 1).await;
    assert_eq!(doc_state(pool, "z").await, "ACK");
    assert_eq!(node_mode(pool).await, "ONLINE");
    clean(&g).await;
}

/// The row of a reading keeps the tax service's own words; a "registered" has none.
#[tokio::test]
async fn the_row_of_a_reading_keeps_the_tax_services_words() {
    let (g, book) = register().await;
    let pool = g.app.db();
    for (info, event, words) in [
        (
            Info::NoLink,
            "REGISTRATION_CHECK_SAYS_NOTHING",
            Some("DPS transport: stub: no link".to_string()),
        ),
        (
            Info::Code(-13),
            "REGISTRATION_CHECK_NOT_REGISTERED",
            Some(refusal(-13).to_string()),
        ),
        (Info::Holds, "REGISTRATION_CHECK_REGISTERED", None),
    ] {
        book.says(FN, info);
        press(&g, check_registration()).await;
        let rows = audit_rows(pool, event).await;
        assert_eq!(rows.len(), 1, "{event}: {rows:?}");
        assert_eq!(rows[0].1["answer"].as_str(), words.as_deref(), "{event}");
    }
}

/// How long until a person may finish the register: the hour less what has passed since the first
/// "not registered".
#[tokio::test]
async fn the_time_left_to_the_confirmation_is_counted_from_the_first_answer() {
    let (g, book) = register().await;
    book.says(FN, Info::Code(-13));
    let left = || async {
        let report = press(&g, check_registration()).await;
        let said = words(&report);
        let (_, after) = said.split_once("confirm_in_secs=").expect("the time left");
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<i64>().unwrap()
    };
    let first = left().await;
    assert_eq!(first, 3_600);
    readings_age(g.app.db(), 600).await;
    let later = left().await;
    assert!((2_900..=3_000).contains(&later), "{later}");
}

/// A wish is used up by an answer that says something. One that says nothing leaves it: the register
/// is asked about again out of turn, ten minutes later, not on the schedule of six hours.
#[tokio::test]
async fn a_wish_outlives_an_answer_that_says_nothing() {
    let (g, book) = register().await;
    let wishes = g.app.registration_wishes();
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    wishes.ask_out_of_turn(FN);
    book.says(FN, Info::NoLink);
    asker.after(&g, 30).await;
    assert_eq!(book.asked_about(FN), 2, "out of turn");
    assert!(wishes.is_filed(FN), "nothing was said: the wish stays");

    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    assert_eq!(book.asked_about(FN), 3, "asked again out of turn");
    assert!(!wishes.is_filed(FN), "used up");
    asker.after(&g, 600).await;
    assert_eq!(book.asked_about(FN), 3, "the schedule again");
}

/// The suspicion ends, and the tax service's latest check is not ours: the tip guard, which could
/// learn nothing while every call was answered "not registered", blocks the register at once under
/// its own cause.
#[tokio::test]
async fn the_tip_guard_runs_at_the_lift() {
    let (g, book) = register().await;
    book.says(FN, Info::Code(-13));
    Asker::new().after(&g, 0).await;
    g.tax.show_a_foreign_check();
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    book.says(FN, Info::Holds);
    let report = press(&g, check_registration()).await;
    assert_eq!(report.exit_code, 0);
    assert!(
        words(&report).contains("mode_after=BLOCKED"),
        "the mode as it is: {report:?}"
    );
    assert_eq!(node_mode(pool).await, "BLOCKED");
    assert_eq!(audit_rows(pool, "TIP_GUARD_STALE_LEDGER").await.len(), 1);
    // The next "registered" has no block of its own to lift.
    let report = press(&g, check_registration()).await;
    assert!(
        words(&report).contains("mode_after=unchanged"),
        "{report:?}"
    );
    assert_eq!(node_mode(pool).await, "BLOCKED", "the guard's block stays");
}

// ─── the wish: any call answered -13 ──────────────────────────────────────────

/// The return probe meets `-13`: it fails as ever, the loop's next look asks, and the register sells
/// offline on — until "registered", when the ordinary probe returns it. `-14` changes nothing.
#[tokio::test]
async fn the_return_probe_refused_13_brings_the_question_forward() {
    for (code, asked) in [(-13, 2), (-14, 1)] {
        let (g, book) = register().await;
        let pool = g.app.db();
        let mut asker = Asker::new();
        asker.after(&g, 0).await;
        go_offline(&g, 20).await;
        issue(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
        book.refuse("statusRro", code);
        book.says(FN, Info::Code(code));
        probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
        assert_eq!(node_mode(pool).await, "OFFLINE");
        issue(&g, CASHIER_A, "SELL", "off-2", CASH_SALE).await;
        asker.after(&g, 30).await;
        assert_eq!(
            book.asked_about(FN),
            asked,
            "{code}: asked in half a minute"
        );
        assert_eq!(node_mode(pool).await, "OFFLINE", "{code}");
        if code == -13 {
            let reading = audit_rows(pool, "REGISTRATION_CHECK_NOT_REGISTERED").await;
            assert_eq!(reading[0].1["asked_by"], "out_of_turn");
            assert!(!g.app.registration_wishes().is_filed(FN), "used up");
            issue(&g, CASHIER_A, "SELL", "off-3", CASH_SALE).await;
            book.refuse_nothing();
            minutes(&g, 1).await;
            assert_eq!(node_mode(pool).await, "OFFLINE", "the probe passes it by");
            book.says(FN, Info::Holds);
            asker.after(&g, 600).await;
            assert_eq!(node_mode(pool).await, "OFFLINE", "the answer moves nothing");
            minutes(&g, 1).await;
            assert_eq!(node_mode(pool).await, "ONLINE");
        }
        clean(&g).await;
    }
}

/// `-13` at the send of an online sale files the wish; `-14` does not. Either is a definite refusal
/// of that document: `REJECTED`, the register at work until the check has asked.
#[tokio::test]
async fn an_online_send_refused_13_files_the_wish_and_14_does_not() {
    for (code, filed) in [(-13, true), (-14, false)] {
        let (g, book) = register().await;
        let pool = g.app.db();
        let mut asker = Asker::new();
        asker.after(&g, 0).await;
        book.refuse("send", code);
        assert_eq!(answer(&g, "SELL", "sale").await.0, 422, "{code}");
        assert_eq!(doc_state(pool, "sale").await, "REJECTED", "{code}");
        assert_eq!(node_mode(pool).await, "ONLINE", "{code}");
        assert_eq!(g.app.registration_wishes().is_filed(FN), filed, "{code}");
        book.says(FN, Info::Code(code));
        asker.after(&g, 30).await;
        assert_eq!(book.asked_about(FN), if filed { 2 } else { 1 }, "{code}");
        assert_eq!(node_mode(pool).await, "ONLINE", "{code}");
        assert_eq!(confirm_in(&g).await.is_some(), filed, "{code}: suspected");
        clean(&g).await;
    }
}

/// The same at the drain.
#[tokio::test]
async fn a_drains_send_refused_13_files_the_wish_and_14_does_not() {
    for (code, filed) in [(-13, true), (-14, false)] {
        let (g, book) = register().await;
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
        link_back(&g).await;
        book.refuse("send", code);
        drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
        assert_eq!(g.app.registration_wishes().is_filed(FN), filed, "{code}");
    }
}

/// Every other loop and action that asks the tax service for a register at work: a `-13` files the
/// wish, the answer it gets is the same as without the watch.
#[tokio::test]
async fn every_watched_entry_files_the_wish() {
    let fns = [FN.to_string()];
    // The convergence of a document that waits `SENT`.
    let (g, book) = register().await;
    let wishes = g.app.registration_wishes();
    g.tax.last_chk_down(true);
    answer(&g, "SELL", "sale").await;
    assert_eq!(doc_state(g.app.db(), "sale").await, "SENT", "fixture");
    book.refuse("lastChk", -13);
    assert!(!wishes.is_filed(FN));
    convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    assert!(wishes.take(FN), "the convergence");

    // A code request; the refresh of the cashiers' roles.
    book.refuse("codes", -13);
    let request = ActionRequest::RequestOfflineCodes {
        fiscal_number: FN.into(),
        size: Some(10),
        di: 1,
    };
    assert_eq!(press(&g, request).await.exit_code, 75);
    assert!(wishes.take(FN), "the code request");
    book.says(FN, Info::Code(-13));
    let (_keep, stop) = watch::channel(false);
    prro::runtime::cashier_roles_refresh::refresh_all(&g.app, &g.registry, &fns, &stop).await;
    assert!(wishes.take(FN), "the roles");

    // The held resolver.
    let (g, book) = register().await;
    let wishes = g.app.registration_wishes();
    g.tax.lose_answer_in(0);
    g.tax.last_chk_down(true);
    answer(&g, "SELL", "sale").await;
    assert_eq!(node_mode(g.app.db()).await, "STOP_MODE", "fixture");
    book.refuse("lastChk", -13);
    let mut held = HeldProbeLoopForTesting::default();
    held.advance(MINUTE);
    held.tick(&g.app, &g.registry, &fns).await;
    assert!(wishes.take(FN), "the held resolver");

    // The operator's retry.
    let_the_window_pass(g.app.db()).await;
    let fiscal_number = FN.to_string();
    let report = press(&g, ActionRequest::RetryDelivery { fiscal_number }).await;
    assert_ne!(report.exit_code, 0);
    assert!(wishes.take(FN), "the retry");
}

fn sources() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn source(path: &str) -> String {
    std::fs::read_to_string(sources().join(path))
        .unwrap()
        .replace("\r\n", "\n")
}

/// The names of the methods between the line `from` and the next line `}`.
fn methods(text: &str, from: &str) -> BTreeMap<String, String> {
    let body = &text[text.find(from).expect(from)..];
    let body = &body[..body.find("\n}\n").unwrap()];
    body.split("\n    async fn ")
        .skip(1)
        .map(|method| {
            let name = method.split(['(', '<']).next().unwrap();
            (name.to_string(), method.to_string())
        })
        .collect()
}

/// The watch wraps EVERY call of the channel: a method added to the trait and not to the watch is red
/// here (a trait method with a default body compiles without it).
#[test]
fn every_call_of_the_channel_is_watched() {
    let channel = methods(&source("transports/dps/channel.rs"), "pub trait DpsChannel");
    let watch = methods(
        &source("services/registration_watch.rs"),
        "impl DpsChannel for RegistrationWatch",
    );
    let names = |m: &BTreeMap<String, String>| m.keys().cloned().collect::<BTreeSet<_>>();
    assert!(channel.len() >= 8, "{:?}", names(&channel));
    assert_eq!(names(&watch), names(&channel));
    for (name, body) in &watch {
        let body: String = body.split_whitespace().collect();
        assert!(body.contains("self.seen("), "{name}");
        let calls = body.matches(&format!("self.inner.{name}(")).count();
        assert_eq!(calls, 1, "{name} goes to the channel once");
        assert_eq!(body.matches("self.inner.").count(), 1, "{name}");
    }
}

fn count_in_sources(needle: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    let mut folders = vec![sources()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let count = std::fs::read_to_string(&path)
                    .unwrap()
                    .matches(needle)
                    .count();
                if count > 0 {
                    let name = path.strip_prefix(sources()).unwrap();
                    found.insert(name.display().to_string().replace('\\', "/"), count);
                }
            }
        }
    }
    found
}

/// The watch is built in ONE place and put on at every entry that talks to the tax service for a
/// register at work.
#[test]
fn the_watch_is_put_on_at_every_entry() {
    assert_eq!(
        count_in_sources("RegistrationWatch::new("),
        BTreeMap::from([("app.rs".to_string(), 1)])
    );
    let entries = [
        // The drain, the convergence, the held resolver, the automatic Z.
        ("app.rs", 4),
        // The retry of a held document, and of a session's refused END.
        ("operator_actions.rs", 2),
        ("runtime/cashier_roles_refresh.rs", 1),
        // A document of the cash program.
        ("runtime/ingress/inline_binding.rs", 1),
        ("services/offline_sync/offline_code_replenish.rs", 1),
        // The return probe.
        ("services/offline_sync/offline_hold.rs", 1),
    ];
    let entries = entries.map(|(file, count)| (file.to_string(), count));
    assert_eq!(
        count_in_sources(".watch_registration("),
        BTreeMap::from(entries)
    );
}

// ─── the page, the config ─────────────────────────────────────────────────────

/// The button asks and says what came of it; the page names the suspicion; a finished register has no
/// button.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_asks_and_says_what_the_tax_service_answered() {
    use admin_ui_common::{get, post, send};
    let (g, book) = register().await;
    let router = admin_router(&g, runner(&g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia");
    let action = format!("{path}/check-registration");
    let suspected = "Іноді це помилка самої ДПС";
    let ask = || async {
        let form = [("csrf", csrf.as_str()), ("confirm", "1")];
        let done = send(&router, post(&action, Some(&cookie), &form)).await;
        assert_eq!(done.status.as_u16(), 200, "{}", done.body);
        done.body
    };

    let page = send(&router, get(&path, Some(&cookie))).await.body;
    assert!(page.contains("/check-registration\""), "{page}");
    assert!(!page.contains(suspected), "{page}");
    let form = [("csrf", csrf.as_str())];
    let confirm = send(&router, post(&action, Some(&cookie), &form)).await;
    assert!(
        confirm
            .body
            .contains("Касу з обліку ця перевірка не знімає"),
        "{}",
        confirm.body
    );
    assert_eq!(book.asked_about(FN), 0, "the confirmation asks nothing");

    let page = ask().await;
    assert!(
        page.contains("ДПС підтвердила: касу зареєстровано."),
        "{page}"
    );
    book.says(FN, Info::Code(-13));
    let page = ask().await;
    assert!(
        page.contains("підтвердити це тут можна буде через 60 хв"),
        "{page}"
    );
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
    let page = send(&router, get(&path, Some(&cookie))).await.body;
    assert!(page.contains(suspected), "{page}");
    assert!(!page.contains("/deregister\""), "too early: {page}");
    readings_age(g.app.db(), 3_660).await;
    let page = ask().await;
    assert!(page.contains("можна вже зараз"), "{page}");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE", "a check only");

    // A person finishes the register: the number typed, the consequences read.
    let page = send(&router, get(&path, Some(&cookie))).await.body;
    assert!(page.contains("/deregister\""), "{page}");
    let action = format!("{path}/deregister");
    let sent = |fields: Vec<(&'static str, &'static str)>| {
        let mut form = vec![("csrf", csrf.as_str())];
        form.extend(fields);
        post(&action, Some(&cookie), &form)
    };
    let wrong = send(
        &router,
        sent(vec![("typed_number", "123"), ("confirm", "1")]),
    )
    .await;
    assert!(wrong.body.contains("введіть її номер"), "{}", wrong.body);
    let read = send(&router, sent(vec![("typed_number", FN)])).await.body;
    for said in ["НАЗАВЖДИ", "ДПС іноді помиляється", "Скасувати це не можна"]
    {
        assert!(read.contains(said), "{said}: {read}");
    }
    assert_eq!(node_mode(g.app.db()).await, "ONLINE", "nothing done yet");
    let done = send(&router, sent(vec![("typed_number", FN), ("confirm", "1")])).await;
    assert_eq!(done.status.as_u16(), 200, "{}", done.body);
    assert_eq!(node_mode(g.app.db()).await, "DEREGISTERED");
    let row = &audit_rows(g.app.db(), "REGISTER_DEREGISTERED").await[0];
    eprintln!("TRACE {row:?}");
    let page = send(&router, get(&path, Some(&cookie))).await.body;
    assert!(!page.contains("/check-registration\""), "{page}");
}

#[test]
fn the_schedule_is_six_hours_by_default_and_stays_in_bounds() {
    let every = |toml: &str| {
        let text = format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n[database]\ndb_path = \"x\"\n\
             secure_db_path = \"y\"\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8447\"\n{toml}"
        );
        AppConfig::from_toml(&text)
            .unwrap()
            .registration
            .clamped_check_every_secs()
    };
    assert_eq!(every(""), (21_600, false));
    assert_eq!(every("[registration]\n"), (21_600, false));
    let set = |secs: u64| every(&format!("[registration]\ncheck_every_secs = {secs}\n"));
    assert_eq!(set(600), (600, false));
    assert_eq!(set(599), (600, true));
    assert_eq!(set(86_400), (86_400, false));
    assert_eq!(set(86_401), (86_400, true));
}

// ─── a suspicion over a stop does not hold the stop (found by the link fuzzer) ─

/// A register stopped over a sale whose answer was lost, with offline codes, and the tax service's
/// first "not registered" recorded.
async fn stopped_and_suspected() -> (Gateway, Arc<Book>, Asker) {
    let (g, book) = register().await;
    let pool = g.app.db();
    let codes: Vec<String> = (0..10).map(|i| format!("SUSP-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .unwrap();
    g.tax.lose_answer_in(0);
    g.tax.last_chk_down(true);
    answer(&g, "SELL", "held").await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
    book.says(FN, Info::Code(-13));
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(attention(&g).await[0], "REGISTRATION_NOT_CONFIRMED");
    (g, book, asker)
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// What a mint would leave: the documents, the next local number, the offline codes taken, the
/// gateway's own requests (a session's BEGIN, an automatic Z).
async fn minted(g: &Gateway) -> [i64; 4] {
    let pool = g.app.db();
    [
        count(pool, "SELECT COUNT(*) FROM fiscal_documents").await,
        count(pool, "SELECT SUM(next_lnd) FROM node_state").await,
        count(
            pool,
            "SELECT COUNT(*) FROM offline_codes WHERE consumed_at IS NOT NULL",
        )
        .await,
        count(
            pool,
            "SELECT COUNT(*) FROM ingress_inbox WHERE idempotency_key LIKE 'autoz-%' \
             OR protocol = 'INTERNAL'",
        )
        .await,
    ]
}

async fn put_in_mode(g: &Gateway, mode: &str) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(FN)
        .execute(g.app.db())
        .await
        .unwrap();
}

/// The first "not registered" met the register in `CRYPTO_DEGRADED`, which has ended since: in `mode`
/// under a standing suspicion.
async fn suspected_in(g: &Gateway, book: &Book, asker: &mut Asker, mode: &str) {
    put_in_mode(g, "CRYPTO_DEGRADED").await;
    book.says(FN, Info::Code(-13));
    asker.after(g, 21_600).await;
    assert_eq!(node_mode(g.app.db()).await, "CRYPTO_DEGRADED");
    assert_eq!(attention(g).await[0], "REGISTRATION_NOT_CONFIRMED");
    put_in_mode(g, mode).await;
}

/// Every document is refused as on a register blocked by the suspicion, nothing is minted, the mode is
/// not moved, the reason is shown.
async fn nothing_is_issued(g: &Gateway) {
    let pool = g.app.db();
    let (before, mode) = (minted(g).await, node_mode(pool).await);
    let refusals = audit_rows(pool, "STAGE_ACQUIRE_BLOCKED_REFUSED")
        .await
        .len();
    for command in ["SELL", "Z_REPORT"] {
        let refused = answer(g, command, &format!("{mode}-{command}")).await;
        assert_eq!(refused, told(503, "NODE_BLOCKED"), "{mode} {command}");
    }
    let rows = audit_rows(pool, "STAGE_ACQUIRE_BLOCKED_REFUSED").await;
    assert_eq!(rows.len(), refusals + 2, "{rows:?}");
    let row = rows[refusals].1.to_string();
    assert!(row.contains("REGISTRATION_NOT_CONFIRMED"), "{row}");
    assert_eq!(minted(g).await, before, "{mode}");
    assert_eq!(node_mode(pool).await, mode, "the guard moves no mode");
    assert_eq!(attention(g).await[0], "REGISTRATION_NOT_CONFIRMED");
    clean(g).await;
}

/// The link drops on a register stopped over a lost answer and suspected: through neither door — the
/// held loop's pass, the next request — does it start selling offline; it answers as it did. Once the
/// tax service says "registered" either door lets it sell offline over the held document.
#[tokio::test]
async fn a_suspected_stopped_register_does_not_sell_offline_when_the_link_drops() {
    for by_the_loop in [true, false] {
        let (mut g, book, mut asker) = stopped_and_suspected().await;
        let stopped = answer(&g, "SELL", "before").await;
        assert_eq!(stopped.0, 503, "{stopped:?}");
        let before = minted(&g).await;
        if !by_the_loop {
            let binding = InlineWritePath::new(g.app.clone(), g.registry.clone());
            g.wp = Arc::new(binding.with_reachability(Arc::new(NoLink(AtomicUsize::new(0)))));
        }
        let held_pass = || async {
            if by_the_loop {
                let mut held = HeldProbeLoopForTesting::default();
                held.tick(&g.app, &g.registry, &[FN.to_string()]).await;
            }
        };
        held_pass().await;
        assert_eq!(answer(&g, "SELL", "off").await, stopped, "{by_the_loop}");
        assert_eq!(node_mode(g.app.db()).await, "STOP_MODE", "{by_the_loop}");
        assert_eq!(minted(&g).await, before);
        assert!(session_states(g.app.db()).await.is_empty());
        assert_eq!(attention(&g).await[0], "REGISTRATION_NOT_CONFIRMED");
        clean(&g).await;

        book.says(FN, Info::Holds);
        asker.after(&g, 600).await;
        held_pass().await;
        assert_eq!(
            answer(&g, "SELL", "off").await,
            told(200, "OFFLINE_LOCAL_ACK"),
            "by the loop: {by_the_loop}"
        );
        assert_eq!(node_mode(g.app.db()).await, "OFFLINE");
        clean(&g).await;
    }
}

/// The held document is settled by `lastChk` while the suspicion stands: the register is `ONLINE` and
/// issues nothing until the tax service says "registered"; the refused request's key is free.
#[tokio::test]
async fn a_suspected_register_sells_nothing_once_its_held_document_is_settled() {
    let (g, book, mut asker) = stopped_and_suspected().await;
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    minutes(&g, 1).await;
    assert_eq!(doc_state(pool, "held").await, "ACK");
    assert_eq!(node_mode(pool).await, "ONLINE");
    nothing_is_issued(&g).await;

    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    issue_online(&g, CASHIER_A, "SELL", "ONLINE-SELL", CASH_SALE).await;
    assert!(attention(&g).await.is_empty());
    clean(&g).await;
}

/// The same for a register that leaves another stop under a suspicion: `CRYPTO_DEGRADED` has ended,
/// into `ONLINE` — nothing until "registered" — or into an offline session with nothing issued in it
/// yet, where it sells as without the suspicion, the BEGIN first.
#[tokio::test]
async fn a_suspected_register_sells_nothing_after_the_crypto_stop_ends() {
    for offline in [false, true] {
        let (g, book) = register().await;
        let mut asker = Asker::new();
        asker.after(&g, 0).await;
        if offline {
            go_offline(&g, 10).await;
        }
        let mode = if offline { "OFFLINE" } else { "ONLINE" };
        suspected_in(&g, &book, &mut asker, mode).await;
        if offline {
            let before = minted(&g).await;
            issue(&g, CASHIER_A, "SELL", "first", CASH_SALE).await;
            let after = minted(&g).await;
            assert_eq!(after[0], before[0] + 2, "the BEGIN and the sale");
            assert_eq!(node_mode(g.app.db()).await, "OFFLINE");
            clean(&g).await;
            continue;
        }
        nothing_is_issued(&g).await;

        book.says(FN, Info::Holds);
        asker.after(&g, 600).await;
        issue_online(&g, CASHIER_A, "SELL", "ONLINE-SELL", CASH_SALE).await;
        clean(&g).await;
    }
}

/// The tip guard's block is lifted by a person (`recheck-tip`, not refused under a suspicion): the
/// register is `ONLINE` and issues nothing until "registered".
#[tokio::test]
async fn a_suspected_register_sells_nothing_after_its_tip_block_is_lifted() {
    let (g, book) = register().await;
    let ours = g.tax.accepted().pop().unwrap();
    g.tax.show_a_foreign_check();
    let mut g = g.restart().await;
    behind(&mut g, &book).await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "BLOCKED", "fixture: the tip guard");
    book.says(FN, Info::Code(-13));
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    g.tax.show_as_latest(&ours);
    let recheck = ActionRequest::RecheckTip {
        fiscal_number: FN.into(),
    };
    assert_eq!(press(&g, recheck).await.exit_code, 0);
    assert_eq!(node_mode(pool).await, "ONLINE", "fixture: lifted");
    nothing_is_issued(&g).await;

    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    issue_online(&g, CASHIER_A, "SELL", "ONLINE-SELL", CASH_SALE).await;
    clean(&g).await;
}

/// A suspicion's row that blocked nothing (it says so: `mode_after`) is not the cause of a block, though
/// it is newer than the tip guard's: a person's recheck lifts the guard's block, and "registered" does
/// not. The rows are production's own; the modes around the suspicion are put by hand — every writer of
/// `BLOCKED` adds a newer row of its own, so no such order of them is known to arise by itself.
#[tokio::test]
async fn a_suspicion_that_blocked_nothing_does_not_hide_the_tip_guards_block() {
    for registered in [false, true] {
        let (g, book) = register().await;
        let ours = g.tax.accepted().pop().unwrap();
        g.tax.show_a_foreign_check();
        let mut g = g.restart().await;
        behind(&mut g, &book).await;
        let pool = g.app.db();
        assert_eq!(node_mode(pool).await, "BLOCKED", "fixture: the tip guard");
        put_in_mode(&g, "ONLINE").await;
        book.says(FN, Info::Code(-13));
        let mut asker = Asker::new();
        asker.after(&g, 0).await;
        let suspicion = audit_rows(pool, "REGISTRATION_NOT_CONFIRMED").await;
        assert_eq!(suspicion.len(), 1, "fixture");
        assert_eq!(suspicion[0].1["mode_after"], "ONLINE", "fixture");
        put_in_mode(&g, "BLOCKED").await;

        if registered {
            book.says(FN, Info::Holds);
            asker.after(&g, 600).await;
            let lifted = audit_rows(pool, "REGISTRATION_CONFIRMED_BLOCK_LIFTED").await;
            assert!(lifted.is_empty(), "not the suspicion's block: {lifted:?}");
            assert_eq!(node_mode(pool).await, "BLOCKED");
        } else {
            g.tax.show_as_latest(&ours);
            let recheck = ActionRequest::RecheckTip {
                fiscal_number: FN.into(),
            };
            let report = press(&g, recheck).await;
            assert_eq!(report.exit_code, 0, "the guard's block: {report:?}");
            assert_eq!(node_mode(pool).await, "ONLINE");
        }
        clean(&g).await;
    }
}

/// The automatic Z of a shift over 24 h waits for the end of the suspicion, whatever the number of
/// its ticks, and spends no attempt of the shift's on it.
#[tokio::test]
async fn the_automatic_z_waits_for_the_end_of_a_suspicion() {
    let (g, book) = register().await;
    let pool = g.app.db();
    let opened_at = (chrono::Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
    sqlx::query("UPDATE fiscal_documents SET business_ts = ? WHERE doc_type = 'SHIFT_OPEN'")
        .bind(opened_at)
        .execute(pool)
        .await
        .unwrap();
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    suspected_in(&g, &book, &mut asker, "ONLINE").await;
    let before = minted(&g).await;
    let fns = [FN.to_string()];
    for _ in 0..7 {
        auto_z_tick_for_testing(&g.app, &g.registry, &fns).await;
    }
    assert_eq!(minted(&g).await, before, "no document and no attempt");
    assert!(audit_rows(pool, "AUTO_Z_ATTEMPTS_EXHAUSTED")
        .await
        .is_empty());

    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    auto_z_tick_for_testing(&g.app, &g.registry, &fns).await;
    let issued =
        "SELECT COUNT(*) FROM fiscal_documents WHERE doc_type = 'Z_REPORT' AND state = 'ACK'";
    assert_eq!(count(pool, issued).await, 1);
    clean(&g).await;
}

/// The link gone, codes enough: the automatic entry leaves a suspected register where it is, and lets
/// it sell offline once the suspicion has ended.
#[tokio::test]
async fn the_automatic_entry_passes_a_suspected_register_by() {
    let (mut g, book) = register().await;
    let codes: Vec<String> = (0..10).map(|i| format!("SUSP-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .unwrap();
    let probe = Arc::new(NoLink(AtomicUsize::new(0)));
    let binding = InlineWritePath::new(g.app.clone(), g.registry.clone());
    g.wp = Arc::new(binding.with_reachability(probe.clone()));
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    suspected_in(&g, &book, &mut asker, "ONLINE").await;
    nothing_is_issued(&g).await;
    assert!(session_states(g.app.db()).await.is_empty());
    assert_eq!(probe.0.load(Ordering::SeqCst), 0, "the link is not asked");

    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    let sold = answer(&g, "SELL", "ONLINE-SELL").await;
    assert_eq!(sold, told(200, "OFFLINE_LOCAL_ACK"));
    clean(&g).await;
}

/// The drain sends, and mints the session's END past the write path's guard, so it does not run under
/// a suspicion: nothing is delivered and nothing minted until "registered". The register does not
/// rest where every sale is refused either: it is back `OFFLINE` in the same session at the drain's
/// first tick. After "registered" the probe returns it and the session closes.
#[tokio::test]
async fn the_drain_waits_for_the_end_of_a_suspicion() {
    let (g, book) = register().await;
    let pool = g.app.db();
    let mut asker = Asker::new();
    asker.after(&g, 0).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    link_back(&g).await;
    suspected_in(&g, &book, &mut asker, "GOING_ONLINE").await;
    let (before, sent) = (minted(&g).await, g.tax.sends());
    minutes(&g, 3).await;
    let by_hand = drain_tick(&g).await.unwrap();
    assert_eq!(by_hand.backlog_size_before(), 0, "the explicit entry too");
    assert_eq!((minted(&g).await, g.tax.sends()), (before, sent));
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(session_states(pool).await, ["OPEN"]);
    assert_eq!(doc_state(pool, "off-1").await, "OFFLINE_LOCAL_ACK");
    clean(&g).await;

    book.says(FN, Info::Holds);
    asker.after(&g, 600).await;
    minutes(&g, 2).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(doc_state(pool, "off-1").await, "ACK");
    assert_eq!(session_states(pool).await, ["CLOSED"]);
    clean(&g).await;
}

/// What the guard costs every document: one search of the audit log's own index, never a scan and
/// never a sort; a register nobody has asked about sells, and the guard writes nothing.
#[tokio::test]
async fn the_guard_reads_by_the_index_and_leaves_a_healthy_register_alone() {
    use prro::services::registration_check::{suspicion_stands, LAST_WORD_SQL};
    let (g, book) = register().await;
    let pool = g.app.db();
    let explain = format!("EXPLAIN QUERY PLAN {LAST_WORD_SQL}");
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&explain)
        .bind(FN)
        .bind("REGISTRATION_CHECK_REGISTERED")
        .bind("REGISTRATION_CHECK_NOT_REGISTERED")
        .fetch_all(pool)
        .await
        .unwrap();
    eprintln!("TRACE plan {plan:?}");
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert_eq!(
        plan[0].3,
        "SEARCH audit_log USING INDEX ix_audit_entity (entity_type=? AND entity_id=?)"
    );

    assert_eq!(book.asked_about(FN), 0, "no reading at all");
    let mark = audit_mark(pool).await;
    issue_online(&g, CASHIER_A, "SELL", "healthy", CASH_SALE).await;
    let rows = rows_since(&g, mark).await;
    assert!(!rows.iter().any(|r| r.contains("REGISTRATION")), "{rows:?}");

    // The worst case, for the record: the register's own rows with no reading among them.
    for rows in [10_000, 90_000] {
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?) \
             INSERT INTO audit_log (entity_type, entity_id, event_type, severity) \
             SELECT 'node_state', ?, 'RETURN_ONLINE_PROBE_FAILED', 'INFO' FROM n",
        )
        .bind(rows)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        let asked = Instant::now();
        assert!(!suspicion_stands(pool, FN).await.unwrap());
        eprintln!("TRACE {rows} more rows: {:?}", asked.elapsed());
    }
    Asker::new().after(&g, 0).await;
    let asked = Instant::now();
    assert!(!suspicion_stands(pool, FN).await.unwrap());
    eprintln!("TRACE after a reading: {:?}", asked.elapsed());
}

/// Every mint of a document row stands behind the guard (`stage_acquire`) or is named here: the
/// drain's END, which passes the guard by, and `App::drain_under_reconcile_mutex` asks for it. The
/// other ways to insert a row are the fixtures' (unit tests begin at the file's first test module).
#[test]
fn every_mint_stands_behind_the_guard_or_is_named() {
    let ways = [
        "insert_prepared_with_header_tx(",
        "insert_prepared_row_tx(",
        "insert_prepared_tx(",
        "insert_prepared(",
        "INTO fiscal_documents",
    ];
    let mut found = BTreeMap::new();
    for way in ways {
        for file in count_in_sources(way).into_keys() {
            let text = source(&file);
            let tests_begin = text
                .match_indices("\nmod ")
                .find(|(at, _)| text[*at..].lines().nth(1).unwrap().contains("test"))
                .map_or(text.len(), |(at, _)| at);
            let count = text[..tests_begin].matches(way).count();
            if count > 0 {
                found.insert((file, way), count);
            }
        }
    }
    let ledger = "db/repositories/fiscal_documents.rs";
    let expected = [
        // The two mints of production.
        ("services/write_path/stage_acquire.rs", ways[0], 1),
        ("services/offline_sync/backlog_drain.rs", ways[0], 1),
        // Their definition, its body (called by the mint and by a fixture's), the fixtures' two.
        (ledger, ways[0], 1),
        (ledger, ways[1], 3),
        (ledger, ways[2], 1),
        (ledger, ways[3], 1),
        (ledger, ways[4], 2),
    ];
    let expected = expected.map(|(file, way, count)| ((file.to_string(), way), count));
    assert_eq!(found, BTreeMap::from(expected));

    // Who asks. May a document be minted in this mode: the write path's guard and what stands before
    // it, the answer to a Z over a shift already closed (which mints nothing), the automatic Z. Does
    // the suspicion stand, in any mode: the entry over a held document, the drain.
    let mint = "registration_check::forbids_minting";
    let stands = "registration_check::suspicion_stands";
    for (file, asks, count) in [
        ("services/write_path/stage_acquire.rs", mint, 1),
        ("services/write_path/inline.rs", mint, 2),
        ("services/write_path/auto_z.rs", mint, 1),
        ("services/offline_sync/drain_interrupt.rs", stands, 1),
        ("app.rs", stands, 1),
    ] {
        let text = source(file);
        let code = text.lines().filter(|l| !l.trim_start().starts_with("//"));
        let asked = code.filter(|l| l.contains(asks));
        assert_eq!(asked.count(), count, "{file}");
    }
}

// ─── D4: the automatic offline entry counts what the document needs ───────────

struct NoLink(AtomicUsize);
#[async_trait]
impl DpsReachability for NoLink {
    async fn reachable(&self, _: Duration) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        false
    }
}

/// A register online with `codes` offline codes, the link gone.
async fn no_link_and(codes: usize) -> Gateway {
    let (mut g, _book) = register().await;
    let binding = InlineWritePath::new(g.app.clone(), g.registry.clone());
    g.wp = Arc::new(binding.with_reachability(Arc::new(NoLink(AtomicUsize::new(0)))));
    let codes: Vec<String> = (0..codes).map(|i| format!("AUTO-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .unwrap();
    g
}

/// The register goes offline by itself only when the document that asks can be issued there: a sale
/// needs its own code, the session's two and the shift's Z after it (4), a Z the BEGIN's and its own
/// (2). Short of that nothing moves and the request can be sent again.
#[tokio::test]
async fn the_automatic_entry_needs_the_codes_of_the_document_that_asks() {
    let served = told(200, "OFFLINE_LOCAL_ACK");
    let refused = told(503, "DPS_UNREACHABLE");
    for (command, codes, expected) in [
        ("SELL", 1, &refused),
        ("SELL", 3, &refused),
        ("SELL", 4, &served),
        ("Z_REPORT", 1, &refused),
        ("Z_REPORT", 2, &served),
    ] {
        let g = no_link_and(codes).await;
        let pool = g.app.db();
        let got = answer(&g, command, "key").await;
        assert_eq!(&got, expected, "{command} with {codes}");
        let (mode, sessions) = (node_mode(pool).await, session_states(pool).await);
        if expected == &served {
            assert_eq!((mode.as_str(), sessions.len()), ("OFFLINE", 1), "{command}");
        } else {
            assert_eq!((mode.as_str(), sessions.len()), ("ONLINE", 0), "{command}");
            let docs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents")
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(docs, 1, "{command} with {codes}: only the shift's opening");
            // The key is free: the same request again is the same question, not a replay.
            assert_eq!(&answer(&g, command, "key").await, expected);
        }
        clean(&g).await;
    }
}
