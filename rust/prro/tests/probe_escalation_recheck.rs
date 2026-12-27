//! «Перевірити в ДПС ще раз» / `prro admin recheck-document` (bd `PRRO_GATE-r2vs`): a document the
//! `SENT` probe sent to manual reconciliation goes back to `SENT` and the same probe asks the tax
//! service once more. Nothing is sent; a refusal changes nothing; the action never lifts a stop.
//!
//! The document of an offline session under the same action is in `invariant_fuzzer_reads.rs` (the
//! return online and the delivery are the service's own loops there); the move's one caller is
//! pinned in `s7_p2_2_sole_seam.rs`.
//!
//! Driven through the real ingress core, write path, boot, convergence tick, action runner, control
//! channel and page router over a stub tax service that keeps what it took; made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;
#[path = "common/not_found_escalation.rs"]
mod not_found_escalation;
mod operator_actions_common;

use admin_ui_common::{get, post, send, visible_text};
use common::attached_check::attached_check;
use drain_stop_common::*;
use not_found_escalation::escalate_not_found;
use prro::db::models::enums::{DocState, Protocol};
use prro::db::models::ids::{DocumentId, DriverId};
use prro::db::repositories::fiscal_documents::{
    allowed_transition, return_probe_escalated_to_sent_tx,
};
use prro::db::repositories::ingress_inbox::{
    recheck_request, reopen_reaped_request_tx, RecheckRequest,
};
use prro::db::tx::with_immediate;
use prro::operator_actions::{report, run_command, ActionReport, ActionRequest};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::reconciliation::online_convergence::TickSummary;
use prro::services::reconciliation::{inbox_reaper, RuntimeView};
use prro::services::write_path::stage_sign::SigningContext;
use serde_json::Value;
use sqlx::SqlitePool;
use std::path::Path;
use std::sync::Arc;

const Z: &str = "Z_REPORT";
const CODE: &str = "DOCUMENT_NOT_CONFIRMED";
const MISMATCH: &str = "BOOT_SENT_LAST_CHK_MISMATCH_RM";
const NOT_FOUND: &str = "SENT_NOT_FOUND_ESCALATED_MANUAL";
const REQUESTED: &str = "OPERATOR_DOCUMENT_RECHECK_REQUESTED";
const BUTTON: &str = "Перевірити в ДПС ще раз";
const SOMEBODY_ELSE: &str = "DPS-SOMEBODY-ELSE";
const Z_WAITS: &str = "Z-звіт каса не прийме, доки документ не підтверджено.";
const STOPPED_TEXT: &str =
    "Касу зупинено. Спершу поверніть касу до роботи, потім перевірте документ ще раз.";
const NOT_ONLINE_TEXT: &str = "Каса не онлайн: шлюз не може запитати ДПС про цей документ. \
                               Повторіть, коли каса повернеться онлайн.";
const SECOND_RECEIPT: &str = "Якщо цей чек після відмови пробивали повторно, у ДПС два чеки: за \
                              потреби оформіть повернення.";
const NOT_REOPENABLE_TEXT: &str =
    "Запит цього документа закрито з іншої причини, тож перевірити його ще раз не можна. \
     Зверніться до підтримки.";
const NO_KEY_TEXT: &str = "Ключ касира для цієї каси не завантажено — служба не може звернутися \
                           до ДПС від її імені.";

/// What the tax service says of a document it had answered with a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Says {
    /// An OK with neither an id nor a content.
    Empty,
    /// A check that is not ours.
    SomebodyElse,
    /// "Not found".
    NotFound,
}

fn say(g: &Gateway, what: Says) {
    match what {
        Says::Empty => {
            g.tax.say_no_document();
            *g.tax.last_id.lock().unwrap() = None;
        }
        Says::SomebodyElse => (g.tax)
            .show_content_as_latest(SOMEBODY_ELSE, &attached_check(b"another program's check")),
        Says::NotFound => g.tax.last_chk_holds_none(),
    }
}

/// One online-convergence tick, as the service's loop runs it (under the register's lease).
async fn tick_online(g: &Gateway) -> TickSummary {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    g.app
        .converge_online_for_fn(FN, &view)
        .await
        .expect("a convergence tick")
}

/// A shift with a confirmed sale `older`, then the online document `command` (`probed`): the tax
/// service answered its send, the confirmation did not come — it rests `SENT`.
async fn a_sent_document(command: &str) -> Gateway {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "older", CASH_SALE).await;
    g.tax.last_chk_down(true);
    let payload = if command == Z { NO_GOODS } else { CASH_SALE };
    let answer = drive(&g, CASHIER_A, command, "probed", payload).await;
    g.tax.last_chk_down(false);
    assert_eq!(doc_state(g.app.db(), "probed").await, "SENT", "{answer:?}");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE", "fixture");
    g
}

/// `probed` in manual reconciliation because the tax service said `says` of it, and says so still.
///
/// This version's probe sends a document there for a check that is not ours only: told that there is
/// no document, it waits. The other two are what an EARLIER version left in the ledger — the same
/// row with an empty number; and the "not found" road (`common/not_found_escalation.rs`).
async fn an_unconfirmed(command: &str, says: Says) -> Gateway {
    let g = a_sent_document(command).await;
    let pool = g.app.db();
    if says == Says::NotFound {
        escalate_not_found(pool, id_of(pool, "probed").await, FN).await;
    } else {
        say(&g, Says::SomebodyElse);
        tick_online(&g).await;
    }
    if says == Says::Empty {
        let told = sqlx::query(
            "UPDATE audit_log SET event_payload_json = \
               json_set(event_payload_json, '$.actual_id_from_dps', '') WHERE event_type = ?",
        )
        .bind(MISMATCH)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(told.rows_affected(), 1, "fixture");
    }
    say(&g, says);
    assert_eq!(doc_state(pool, "probed").await, RMR, "fixture: {says:?}");
    let mode = match says {
        Says::NotFound => "STOP_MODE",
        _ => "ONLINE",
    };
    assert_eq!(node_mode(pool).await, mode, "fixture: {says:?}");
    g
}

/// The `document_id` of the document of request `idem`.
async fn id_of(pool: &SqlitePool, idem: &str) -> DocumentId {
    let id: Vec<u8> = sqlx::query_scalar(
        "SELECT fd.document_id FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    DocumentId::from_bytes(id.try_into().unwrap())
}

fn hex_of(id: DocumentId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

async fn request(pool: &SqlitePool, idem: &str) -> ActionRequest {
    ActionRequest::RecheckDocument {
        fiscal_number: FN.into(),
        document_id: hex_of(id_of(pool, idem).await),
    }
}

/// The service's one implementation of an action, and what the command line prints of it.
async fn act(g: &Gateway, request: ActionRequest) -> ActionReport {
    let command = request.command();
    let action = request.parse().expect("well formed");
    let said = report(command, &runner(g).execute(&action, None).await);
    eprintln!("TRACE {command}: {said:?}");
    said
}

async fn recheck(g: &Gateway) -> ActionReport {
    act(g, request(g.app.db(), "probed").await).await
}

/// The request row of `idem`: `(status, processed_at)`.
async fn request_row(pool: &SqlitePool, idem: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, processed_at FROM ingress_inbox WHERE idempotency_key = ?")
        .bind(idem)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn request_status(pool: &SqlitePool) -> String {
    request_row(pool, "probed").await.0
}

/// The inbox reaper's sweep, as every start runs it: `probed`'s request, whose document nobody ruled
/// on, is left open and nothing is written.
async fn left_open_by_the_reaper(pool: &SqlitePool) {
    let was = request_row(pool, "probed").await;
    assert_eq!(was.0, "PROCESSING", "fixture");
    let mark = audit_mark(pool).await;
    let swept = inbox_reaper::sweep(pool, None).await.expect("a sweep");
    assert_eq!(swept.in_flight_skipped, 1, "{swept:?}");
    assert_eq!(request_row(pool, "probed").await, was);
    assert_eq!(audit_since(pool, mark).await, vec![], "no reaper row");
}

/// `probed`'s request as the reaper of an EARLIER version left it: closed for its document in manual
/// reconciliation, with the reaper's own audit row. This version's reaper leaves it open first.
async fn reap(pool: &SqlitePool) {
    left_open_by_the_reaper(pool).await;
    for sql in [
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) \
         SELECT 'ingress_inbox', lower(hex(request_id)), 'INBOX_REAPER_FAILED_DOC_TERMINALISED', \
                'WARNING', json_object('request_id', lower(hex(request_id)), \
                  'prior_status', status, 'doc_state', 'REQUIRES_MANUAL_RECONCILIATION') \
         FROM ingress_inbox WHERE idempotency_key = 'probed'",
        "UPDATE ingress_inbox SET status = 'REJECTED' WHERE idempotency_key = 'probed'",
    ] {
        let changed = sqlx::query(sql).execute(pool).await.unwrap();
        assert_eq!(changed.rows_affected(), 1, "fixture: {sql}");
    }
}

/// What the client gets, sending the request of the sale `probed` again: the HTTP status, the code
/// or the document's state, the receipt's fiscal number.
async fn replay(g: &Gateway) -> (u16, String, Option<String>) {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SELL","idempotency_key":"probed","cashier_id":"{CASHIER_A}","department":null,"return_check_number":null,"payload":{CASH_SALE}}}"#
    );
    let command: CanonicalCommand = serde_json::from_str(&body).expect("a command");
    let answer = handle_command(
        &command,
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        &*g.wp,
    )
    .await;
    match answer.body {
        IngressBody::Success(r) => (answer.http_status, r.document_state, r.fiscal_id),
        IngressBody::Error(e) => (answer.http_status, e.error_code, None),
        IngressBody::XReport(_) => unreachable!("a sale"),
    }
}

/// The exit code, and the one line of the answer: its word and a piece of its tail.
fn assert_said(said: &ActionReport, exit_code: i32, word: &str, tail: &str) {
    assert_eq!(said.exit_code, exit_code, "{said:?}");
    assert!(said.stderr.is_empty(), "{said:?}");
    assert_eq!(said.stdout.len(), 1, "{said:?}");
    let line = &said.stdout[0];
    let head = format!("ADMIN_RECHECK_DOCUMENT {word} fiscal_number={FN} ");
    assert!(line.starts_with(&head) && line.contains(tail), "{line}");
}

/// `document` refused `code`: exit 64, nothing changed, no row written, the tax service not asked.
async fn assert_refused_with_nothing_changed(g: &Gateway, idem: &str, code: &str) {
    let pool = g.app.db();
    let was = everything(g, idem).await;
    let said = act(g, request(pool, idem).await).await;
    assert_eq!(said.exit_code, 64, "{said:?}");
    assert!(said.stdout.is_empty(), "{said:?}");
    assert!(
        said.stderr.iter().any(|l| l.contains(&format!("({code})"))),
        "{code}: {said:?}"
    );
    let now = everything(g, idem).await;
    assert_eq!(now, was, "{code}: something changed");
}

/// The ledger, every column of the document of request `idem`, its request row, the newest audit
/// row, and how many times the tax service was asked.
async fn everything(g: &Gateway, idem: &str) -> impl PartialEq + std::fmt::Debug {
    let pool = g.app.db();
    (
        ledger(pool).await,
        row_of(pool, idem).await,
        request_row(pool, idem).await,
        audit_mark(pool).await,
        g.tax.last_chks(),
    )
}

/// Every column of the document of request `idem` but `updated_at`, as `(name, quoted value)`.
async fn row_of(pool: &SqlitePool, idem: &str) -> Vec<(String, String)> {
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_table_info('fiscal_documents') WHERE name <> 'updated_at' \
         ORDER BY cid",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    for named in [
        "state",
        "lnd",
        "server_fiscal_no",
        "previous_hash",
        "unsigned_xml_sha256",
        "chain_superseded_at",
    ] {
        assert!(columns.iter().any(|c| c == named), "{named}: {columns:?}");
    }
    let id = id_of(pool, idem).await.as_bytes().to_vec();
    let mut row = Vec::new();
    for column in columns {
        let value: String = sqlx::query_scalar(&format!(
            "SELECT quote(\"{column}\") FROM fiscal_documents WHERE document_id = ?"
        ))
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap();
        row.push((column, value));
    }
    row
}

/// The chain seed.
async fn seed(pool: &SqlitePool) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn violations(pool: &SqlitePool) -> String {
    let found = prro::db::invariant_scan::scan(pool).await.expect("a scan");
    format!("{found:#?}")
}

/// `probed`'s probes: how many were put.
async fn probes(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM transport_trace WHERE document_id = ? AND is_probe = 1",
    )
    .bind(id_of(pool, "probed").await.as_bytes().to_vec())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn not_confirmed_in_status(pool: &SqlitePool) -> bool {
    let status = prro::runtime::ingress::server::build_status(pool, FN, None)
        .await
        .expect("the status");
    status.attention.iter().any(|c| c == CODE)
}

/// The register's maintenance page, signed in.
struct Page {
    router: axum::Router,
    cookie: String,
    csrf: String,
    body: String,
}

fn page_path() -> String {
    format!("/kasa/{FN}/obsluhovuvannia")
}

async fn page(g: &Gateway) -> Page {
    let router = admin_router(g, runner(g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let r = send(&router, get(&page_path(), Some(&cookie))).await;
    assert_eq!(r.status.as_u16(), 200);
    Page {
        router,
        cookie,
        csrf,
        body: r.body,
    }
}

impl Page {
    fn says(&self) -> String {
        visible_text(&self.body)
    }

    /// The button «Перевірити в ДПС ще раз» stands on the page.
    fn offers_the_recheck(&self) -> bool {
        let form = format!("action=\"{}/recheck-document\"", page_path());
        assert_eq!(
            self.body.contains(&form),
            self.body.contains(BUTTON),
            "the form and its button go together"
        );
        self.body.contains(&form)
    }

    /// The button pressed for `document`: the confirmation, or — with `confirm` — the action.
    async fn press(&self, document: DocumentId, confirm: bool) -> (u16, String) {
        let id = hex_of(document);
        let mut form = vec![("document_id", id.as_str()), ("csrf", self.csrf.as_str())];
        if confirm {
            form.push(("confirm", "1"));
        }
        let path = format!("{}/recheck-document", page_path());
        let r = send(&self.router, post(&path, Some(&self.cookie), &form)).await;
        (r.status.as_u16(), visible_text(&r.body))
    }
}

// ─── 1, 2. confirmed ────────────────────────────────────────────────────────────

/// The tax service named no document, and later shows this one: confirmed; the line, the code and
/// the refusal of the shift's Z go away with it. The document is not sent again.
#[tokio::test]
async fn a_document_the_tax_service_shows_after_all_is_confirmed_and_the_z_goes_through() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    let refused = drive(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    assert_eq!(
        (refused.status, refused.code.as_str()),
        (503, "Z_QUIESCENCE_PENDING"),
        "{refused:?}"
    );
    assert!(not_confirmed_in_status(pool).await);
    assert!(page(&g).await.says().contains(&own));

    g.tax.show_as_latest(&own);
    let (sends, mark) = (g.tax.sends(), audit_mark(pool).await);
    let was = seed(pool).await;
    assert_said(&recheck(&g).await, 0, "CONFIRMED", "document_state=ACK");
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(seed(pool).await, was, "the seed is where the send left it");
    let written = audit_since(pool, mark).await;
    assert_eq!(
        written[0],
        (REQUESTED.to_string(), "INFO".to_string()),
        "the request's row comes first: {written:?}"
    );

    assert!(!not_confirmed_in_status(pool).await);
    let now = page(&g).await;
    assert!(!now.offers_the_recheck());
    assert!(
        !now.says().contains("не зміг підтвердити"),
        "{}",
        now.says()
    );
    issue_online(&g, CASHIER_A, Z, "z-2", NO_GOODS).await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The register sold on while the document waited for a person: the tax service names the NEWER
/// document of ours, whose own chain link proves this one held — confirmed.
#[tokio::test]
async fn a_newer_document_of_ours_confirms_it() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SELL", "newer", CASH_SALE).await;
    assert_eq!(
        doc_state(pool, "probed").await,
        RMR,
        "nothing asks by itself"
    );
    assert_said(&recheck(&g).await, 0, "CONFIRMED", "document_state=ACK");
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    issue_online(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The sale `probed`, its request closed by the inbox reaper before the press, or not yet: confirmed
/// all the same — the document `ACK`, its request `DONE`, a replay of its key answers this very
/// receipt, the shift's Z goes through. Only what was closed is reopened, recorded and warned about.
/// Closed — by the reaper of an earlier version: this one's leaves such a request open.
async fn confirmed_with_its_request(reaped: bool) {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    if reaped {
        reap(pool).await;
    }
    // Nobody ruled on the document: not "rejected", whatever became of its request.
    let (status, code, _) = replay(&g).await;
    assert_eq!((status, code.as_str()), (202, "AWAITS_OPERATOR_RULING"));
    assert_eq!(
        request_status(pool).await,
        if reaped { "REJECTED" } else { "PROCESSING" }
    );

    g.tax.show_as_latest(&own);
    let mut said = recheck(&g).await;
    if reaped {
        assert_eq!(said.stdout.len(), 2, "{said:?}");
        assert_eq!(said.stdout.pop().unwrap(), SECOND_RECEIPT);
    }
    assert_said(&said, 0, "CONFIRMED", "document_state=");
    let (_, payload) = &audit_rows(pool, REQUESTED).await[0];
    assert_eq!(payload["request_reopened"], reaped);
    let request_id: String = sqlx::query_scalar(
        "SELECT lower(hex(request_id)) FROM ingress_inbox WHERE idempotency_key = 'probed'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let recorded = reaped.then_some(request_id.as_str());
    assert_eq!(payload["request_id"].as_str(), recorded);

    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    assert_eq!(request_status(pool).await, "DONE");
    assert_eq!(replay(&g).await, (200, "ACK".to_string(), Some(own)));
    issue_online(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The document waited for a person past a start, or past the reaper's fifteen minutes, under a
/// version whose reaper closed its request: its client has been told "rejected" by then.
#[tokio::test]
async fn a_document_whose_request_the_reaper_has_closed_is_confirmed_with_it() {
    confirmed_with_its_request(true).await;
}

#[tokio::test]
async fn a_document_whose_request_is_still_open_is_confirmed_with_it() {
    confirmed_with_its_request(false).await;
}

// ─── 3. not confirmed ───────────────────────────────────────────────────────────

/// "No" again, its request reopened: the request is NOT closed again (the name is of the time when
/// the reaper closed it) — it waits with its document, and its client is answered what it was
/// answered before the press. It may be asked again, and the tax service's "yes" is still taken.
#[tokio::test]
async fn not_confirmed_again_the_request_is_closed_again() {
    let g = an_unconfirmed("SELL", Says::SomebodyElse).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    reap(pool).await;
    let told = replay(&g).await;
    assert_eq!((told.0, told.1.as_str()), (202, "AWAITS_OPERATOR_RULING"));
    assert_said(&recheck(&g).await, 65, "NOT_CONFIRMED", SOMEBODY_ELSE);
    assert_eq!(doc_state(pool, "probed").await, RMR);
    left_open_by_the_reaper(pool).await;
    assert_eq!(replay(&g).await, told);
    prro::db::invariant_scan::assert_clean(pool).await;

    g.tax.show_as_latest(&own);
    let said = recheck(&g).await;
    assert_eq!(said.exit_code, 0, "{said:?}");
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    assert_eq!(request_status(pool).await, "DONE");
}

/// The tax service still names a check that is not ours: manual reconciliation again, the whole
/// ledger as it was before the press; what stays of the attempt is its audit rows and its probe.
#[tokio::test]
async fn a_foreign_check_again_leaves_everything_as_it_was() {
    let g = an_unconfirmed("SELL", Says::SomebodyElse).await;
    let pool = g.app.db();
    let was = (
        row_of(pool, "probed").await,
        ledger(pool).await,
        seed(pool).await,
        violations(pool).await,
    );
    let (mark, asked) = (audit_mark(pool).await, g.tax.last_chks());
    let said = recheck(&g).await;
    let named = format!("dps_last_chk_id={SOMEBODY_ELSE} ");
    assert_said(&said, 65, "NOT_CONFIRMED", &named);
    let now = (
        row_of(pool, "probed").await,
        ledger(pool).await,
        seed(pool).await,
        violations(pool).await,
    );
    assert_eq!(now, was);
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(g.tax.last_chks(), asked + 1, "one question");
    assert_eq!(
        audit_since(pool, mark).await,
        vec![
            (REQUESTED.to_string(), "INFO".to_string()),
            (MISMATCH.to_string(), "ERROR".to_string())
        ]
    );
    let (entity, payload) = &audit_rows(pool, REQUESTED).await[0];
    let id = hex_of(id_of(pool, "probed").await);
    assert_eq!(*entity, id);
    assert_eq!(payload["document_id"], id.as_str());
    assert_eq!(payload["doc_type"], "SELL");
    assert_eq!(payload["escalated_by"], MISMATCH);
    assert_eq!(payload["entrance"], "cli");
    assert!(not_confirmed_in_status(pool).await);
    assert!(page(&g).await.offers_the_recheck(), "it may be asked again");
}

/// "No document" again, in either shape. The register was stopped by the first one: the recheck waits
/// for «Зняти стоп», which this document does not hold back. The second settles nothing (rule G4 of
/// the one reading of the tax service's answer; until 2026-12-26 it stopped the register again, and
/// the test's name is from then): the document rests `SENT`, the register works, the gateway asks
/// again by itself.
#[tokio::test]
async fn not_found_again_stops_the_register_again() {
    let g = an_unconfirmed("SELL", Says::NotFound).await;
    let pool = g.app.db();
    assert_refused_with_nothing_changed(&g, "probed", "RECHECK_REGISTER_STOPPED").await;
    let lifted = act(
        &g,
        ActionRequest::ResetStopMode {
            fiscal_number: FN.into(),
            reason: "the document is checked with the tax service".into(),
        },
    )
    .await;
    assert_eq!(lifted.exit_code, 0, "{lifted:?}");
    assert_eq!(node_mode(pool).await, "ONLINE");
    let was = seed(pool).await;

    assert_said(&recheck(&g).await, 0, "NOT_YET", "reason=ANSWER_BEHIND ");
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(seed(pool).await, was);
    assert_eq!(audit_rows(pool, NOT_FOUND).await.len(), 1, "no new one");
    let requested = audit_rows(pool, REQUESTED).await;
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0].1["escalated_by"], NOT_FOUND);
    prro::db::invariant_scan::assert_clean(pool).await;

    // The other shape, to the document an earlier version sent to a person for it.
    let g = an_unconfirmed("SELL", Says::Empty).await;
    assert_said(&recheck(&g).await, 0, "NOT_YET", "reason=ANSWER_BEHIND ");
    assert_eq!(doc_state(g.app.db(), "probed").await, "SENT");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
}

// ─── 4, 5. not yet ──────────────────────────────────────────────────────────────

/// The tax service names our older document: its answer is late. The document rests `SENT`, the
/// second answer says so too, and the tick confirms it once the tax service answers the truth.
#[tokio::test]
async fn an_answer_that_is_behind_leaves_it_to_the_tick() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    let older = server_number(pool, "older").await.expect("its number");
    g.tax.show_as_latest(&older);
    assert_said(&recheck(&g).await, 0, "NOT_YET", "reason=ANSWER_BEHIND ");
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert!(!not_confirmed_in_status(pool).await);
    prro::db::invariant_scan::assert_clean(pool).await;

    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "SENT", "still late");
    g.tax.show_as_latest(&own);
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// "Not yet" says in words what the tax service answered, not only the stable word.
#[tokio::test]
async fn not_yet_says_in_words_what_was_answered() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let told = "reason=ANSWER_BEHIND — the tax service named no document of this register; \
                the gateway asks again by itself";
    assert_said(&recheck(&g).await, 0, "NOT_YET", told);
}

/// No answer: the document rests `SENT` — the ledger a crash between the move and the question
/// leaves too. The service starts again on the same database, asks, and the document is confirmed.
#[tokio::test]
async fn no_answer_leaves_it_to_the_next_start() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let own = server_number(g.app.db(), "probed").await.expect("a number");
    g.tax.last_chk_down(true);
    assert_said(&recheck(&g).await, 0, "NOT_YET", "reason=NO_ANSWER ");
    assert_eq!(doc_state(g.app.db(), "probed").await, "SENT");
    g.tax.last_chk_down(false);
    g.tax.show_as_latest(&own);
    let sends = g.tax.sends();
    let g = g.restart().await;
    let pool = g.app.db();
    // The start's own probe takes a `SENT` document to `KVT1`; the first tick does the rest.
    assert_eq!(doc_state(pool, "probed").await, "KVT1");
    assert_eq!(node_mode(pool).await, "ONLINE");
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The answer is told by its own kind, never as "no answer": the tax service names another document of
/// ours that waits for a person's ruling; it refuses the question itself with a definite code. Either
/// way the document rests `SENT` and the register works.
#[tokio::test]
async fn an_undecided_document_and_a_refused_question_are_told_as_what_they_are() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let open = server_number(pool, "open").await.expect("its number");
    // Constructed by hand: nothing puts the opening of a working shift there.
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION' \
         WHERE fiscal_number = ? AND server_fiscal_no = ?",
    )
    .bind(FN)
    .bind(&open)
    .execute(pool)
    .await
    .unwrap();
    g.tax.show_as_latest(&open);
    let told = "reason=UNDECIDED_DOCUMENT_NAMED ";
    assert_said(&recheck(&g).await, 0, "NOT_YET", told);
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!(node_mode(pool).await, "ONLINE");

    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    g.tax.answer_last_chk_in(0, LastChkReply::Coded(-5));
    assert_said(&recheck(&g).await, 0, "NOT_YET", "reason=QUESTION_REFUSED ");
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!(node_mode(pool).await, "ONLINE");
}

/// A document of an offline session is the delivery's in ANY mode: the action asks nothing about it,
/// even where the online road would.
///
/// CONSTRUCTED: the document is put into the offline session, and the register back `ONLINE`, by
/// hand. The product's own road, the register `OFFLINE` over the session, is in
/// `invariant_fuzzer_reads.rs` — there the online road would ask nothing either.
#[tokio::test]
async fn a_document_of_an_offline_session_is_not_asked_about_here() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    g.tax.show_as_latest(&own);
    go_offline(&g, 3).await;
    set_mode(pool, "ONLINE").await;
    let put = sqlx::query(
        "UPDATE fiscal_documents \
         SET offline_session_id = (SELECT offline_session_id FROM offline_sessions) \
         WHERE document_id = ?",
    )
    .bind(id_of(pool, "probed").await.as_bytes().to_vec())
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(put.rows_affected(), 1);
    let (asked, probed) = (g.tax.last_chks(), probes(pool).await);
    let said = recheck(&g).await;
    assert_said(&said, 0, "NOT_YET", "reason=LEFT_TO_OFFLINE_DELIVERY ");
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!((g.tax.last_chks(), probes(pool).await), (asked, probed));
}

// ─── 7. refusals ────────────────────────────────────────────────────────────────

/// Not in manual reconciliation at all; there by a person's ruling; no such document.
#[tokio::test]
async fn a_document_the_probe_did_not_send_there_is_refused() {
    const NOT_ONE: &str = "RECHECK_NOT_A_PROBE_ESCALATION";
    let g = a_sent_document("SELL").await;
    assert_refused_with_nothing_changed(&g, "probed", NOT_ONE).await;
    assert_refused_with_nothing_changed(&g, "older", NOT_ONE).await;
    let nobody = act(
        &g,
        ActionRequest::RecheckDocument {
            fiscal_number: FN.into(),
            document_id: "ab".repeat(16),
        },
    )
    .await;
    assert_eq!(nobody.exit_code, 64, "{nobody:?}");
    assert!(nobody.stderr[0].contains(NOT_ONE), "{nobody:?}");

    // A sale the tax service never got, ruled "not accepted" by a person.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    g.tax.drop_send_in(0);
    drive(&g, CASHIER_A, "SELL", "ruled", CASH_SALE).await;
    let rid = pending_reservation_hex(pool).await;
    let bytes: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&rid[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    prro::admin::resolve_operator_pending(
        pool,
        FN,
        bytes.try_into().unwrap(),
        prro::db::repositories::delivery_reservation::OperatorResolution::NotAccepted,
    )
    .await
    .expect("the ruling");
    assert_eq!(doc_state(pool, "ruled").await, RMR, "fixture");
    assert_eq!(node_mode(pool).await, "ONLINE", "fixture");
    assert_refused_with_nothing_changed(&g, "ruled", NOT_ONE).await;
    assert!(!not_confirmed_in_status(pool).await);
    assert!(!page(&g).await.offers_the_recheck());
}

/// The document's NEWEST escalation decides, not any: the probe's row under a newer row of another
/// event does not make it a probe's document.
///
/// CONSTRUCTED: one audit row is inserted by hand. No product path writes it today — a ruling and a
/// refused re-drive need the document in `SENDING` / `ERROR_RETRYABLE`, and nothing takes a document
/// that has been `SENT` back there.
#[tokio::test]
async fn an_older_row_of_the_probe_does_not_answer_for_a_newer_escalation() {
    for event in [
        "BOOT_ER_ESCALATED_TO_MANUAL",
        "BOOT_ER_BUDGET_EXHAUSTED",
        "OFFLINE_DRAIN_ER_ESCALATED_TO_MANUAL",
        "OPERATOR_COMPLETION",
    ] {
        let g = an_unconfirmed("SELL", Says::Empty).await;
        let pool = g.app.db();
        let id = id_of(pool, "probed").await;
        assert!(not_confirmed_in_status(pool).await, "fixture");
        let (entity_type, entity, payload) = if event == "OPERATOR_COMPLETION" {
            let reservation: String = sqlx::query_scalar(
                "SELECT lower(hex(reservation_id)) FROM delivery_reservation \
                 WHERE document_id = ?",
            )
            .bind(id.as_bytes().to_vec())
            .fetch_one(pool)
            .await
            .unwrap();
            let ruling = r#"{"resolution":"NotAccepted"}"#;
            ("delivery_reservation", reservation, ruling)
        } else {
            ("fiscal_document", hex_of(id), "{}")
        };
        sqlx::query(
            "INSERT INTO audit_log \
             (entity_type, entity_id, event_type, severity, event_payload_json) \
             VALUES (?, ?, ?, 'CRITICAL', ?)",
        )
        .bind(entity_type)
        .bind(entity)
        .bind(event)
        .bind(payload)
        .execute(pool)
        .await
        .unwrap();
        assert_refused_with_nothing_changed(&g, "probed", "RECHECK_NOT_A_PROBE_ESCALATION").await;
        assert!(!not_confirmed_in_status(pool).await, "{event}");
    }
}

/// Constructed by hand: a mark that a ruling took the document out of the chain.
async fn supersede(pool: &SqlitePool, idem: &str) {
    let id = id_of(pool, idem).await.as_bytes().to_vec();
    sqlx::query(
        "UPDATE fiscal_documents SET chain_superseded_at = datetime('now') WHERE document_id = ?",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// A document taken out of the chain is refused.
#[tokio::test]
async fn a_superseded_document_is_refused() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    supersede(g.app.db(), "probed").await;
    assert_refused_with_nothing_changed(&g, "probed", "RECHECK_NOT_A_PROBE_ESCALATION").await;
}

/// The register's current shift is in manual reconciliation (the projection, set by hand): nothing
/// asks about its documents, the shift comes first.
#[tokio::test]
async fn a_shift_in_manual_reconciliation_comes_first() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    g.tax.show_as_latest(&own);
    sqlx::query("UPDATE node_state SET shift_state = ? WHERE fiscal_number = ?")
        .bind(RMR)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    assert_refused_with_nothing_changed(&g, "probed", "RECHECK_SHIFT_IN_MANUAL_RECONCILIATION")
        .await;
    let now = page(&g).await;
    assert!(!now.offers_the_recheck());
    assert!(
        now.says().contains("Зміна каси чекає ручної звірки."),
        "{}",
        now.says()
    );
}

/// The register's mode, set by hand.
async fn set_mode(pool: &SqlitePool, mode: &str) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// A stopped register asks nobody: the document stays where a person sees it, though the tax
/// service would confirm it now. The page keeps its line, with the reason in the button's place.
#[tokio::test]
async fn a_stopped_register_is_returned_to_work_first() {
    for mode in ["STOP_MODE", "BLOCKED", "CRYPTO_DEGRADED"] {
        let g = an_unconfirmed("SELL", Says::Empty).await;
        let pool = g.app.db();
        let own = server_number(pool, "probed").await.expect("its number");
        g.tax.show_as_latest(&own);
        set_mode(pool, mode).await;
        assert_refused_with_nothing_changed(&g, "probed", "RECHECK_REGISTER_STOPPED").await;
        let now = page(&g).await;
        assert!(!now.offers_the_recheck(), "{mode}");
        assert!(now.says().contains(&own), "{mode}: {}", now.says());
        assert!(now.says().contains(STOPPED_TEXT), "{mode}: {}", now.says());
        assert!(not_confirmed_in_status(pool).await, "{mode}");
    }
}

/// A document issued online, on a register that is not `ONLINE`: no road asks about it there, so it
/// does not leave manual reconciliation. `OFFLINE` is the register's own; the other two are set by
/// hand.
#[tokio::test]
async fn a_register_that_is_not_online_waits_with_an_online_document() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    g.tax.show_as_latest(&own);
    go_offline(&g, 3).await;
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture");
    for mode in ["OFFLINE", "GOING_OFFLINE", "GOING_ONLINE"] {
        set_mode(pool, mode).await;
        assert_refused_with_nothing_changed(&g, "probed", "RECHECK_REGISTER_NOT_ONLINE").await;
        let now = page(&g).await;
        assert!(!now.offers_the_recheck(), "{mode}");
        assert!(now.says().contains(&own), "{mode}: {}", now.says());
        assert!(
            now.says().contains(NOT_ONLINE_TEXT),
            "{mode}: {}",
            now.says()
        );
    }
}

/// A request the reaper did not close for this document is not reopened: the whole action is refused.
///
/// CONSTRUCTED: the row's state is set by hand. No product path leaves an online document of the
/// probe with such a request (`REJECTED` here has no row of the reaper behind it).
#[tokio::test]
async fn a_request_closed_for_another_reason_is_not_reopened() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    g.tax.show_as_latest(&own);
    for status in ["NEW", "DONE", "ERROR", "REJECTED"] {
        sqlx::query("UPDATE ingress_inbox SET status = ? WHERE idempotency_key = 'probed'")
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
        assert_refused_with_nothing_changed(&g, "probed", "RECHECK_REQUEST_NOT_REOPENABLE").await;
        let now = page(&g).await;
        assert!(!now.offers_the_recheck(), "{status}");
        assert!(
            now.says().contains(NOT_REOPENABLE_TEXT),
            "{status}: {}",
            now.says()
        );
        assert!(not_confirmed_in_status(pool).await, "{status}");
    }
}

/// The register's key does not load.
struct NoKey;

#[async_trait::async_trait]
impl OperatorKeyLoader for NoKey {
    async fn load(
        &self,
        _operator_id: &str,
        key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Err(KeyLoadFailure::FileNotFound(key_path.to_path_buf()))
    }
}

/// The service has no key of the register: nobody can ask in its name. The press is refused in the
/// words of its neighbours, the page shows them in the button's place.
#[tokio::test]
async fn without_the_registers_key_nothing_is_asked() {
    let mut g = an_unconfirmed("SELL", Says::Empty).await;
    let own = server_number(g.app.db(), "probed").await.expect("a number");
    g.tax.show_as_latest(&own);
    let id = id_of(g.app.db(), "probed").await;
    let before = page(&g).await;
    assert!(before.offers_the_recheck(), "fixture");
    let registry =
        BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), g.tax.clone(), &NoKey)
            .await
            .expect("a registry");
    g.registry = Arc::new(registry);
    let pool = g.app.db();

    let was = everything(&g, "probed").await;
    let said = recheck(&g).await;
    assert_eq!(said.exit_code, 64, "{said:?}");
    assert!(
        said.stdout.is_empty() && !said.stderr.is_empty(),
        "{said:?}"
    );
    assert_eq!(everything(&g, "probed").await, was);
    let now = page(&g).await;
    assert!(!now.offers_the_recheck());
    assert!(now.says().contains(&own), "{}", now.says());
    assert!(now.says().contains(NO_KEY_TEXT), "{}", now.says());
    // The page's press leaves the record of the call every press leaves, and nothing else.
    let (kept, asked) = (
        (ledger(pool).await, row_of(pool, "probed").await),
        g.tax.last_chks(),
    );
    let (status, text) = now.press(id, true).await;
    assert_ne!(status, 200, "{text}");
    assert!(text.contains(NO_KEY_TEXT), "{text}");
    assert!(audit_rows(pool, REQUESTED).await.is_empty());
    assert_eq!(
        (ledger(pool).await, row_of(pool, "probed").await),
        kept,
        "something changed"
    );
    assert_eq!(request_status(pool).await, "PROCESSING");
    assert_eq!(g.tax.last_chks(), asked);
}

// ─── 8. the two entrances ───────────────────────────────────────────────────────

/// The page's line for each of the three answers — the document's number, its type, what the tax
/// service said, and that the Z waits, for a receipt only — with the button, or, on the register the
/// "not found" stopped, the reason.
#[tokio::test]
async fn the_page_says_what_the_tax_service_answered() {
    let somebody = format!("ДПС назвала останнім інший документ (№ {SOMEBODY_ELSE}).");
    for (command, word, says, reason) in [
        (
            "SELL",
            "продаж",
            Says::Empty,
            "ДПС відповіла, що документів каси немає.",
        ),
        ("SELL", "продаж", Says::SomebodyElse, somebody.as_str()),
        ("SELL", "продаж", Says::NotFound, "ДПС не знайшла документ."),
        (
            Z,
            "Z-звіт",
            Says::Empty,
            "ДПС відповіла, що документів каси немає.",
        ),
    ] {
        let g = an_unconfirmed(command, says).await;
        let pool = g.app.db();
        let own = server_number(pool, "probed").await.expect("its number");
        let now = page(&g).await;
        let said = now.says();
        let line = format!("Документ № {own} ({word}) шлюз не зміг підтвердити в ДПС (");
        assert!(said.contains(&line), "{command}, {says:?}: {said}");
        assert!(said.contains(reason), "{command}, {says:?}: {said}");
        assert_eq!(said.contains(Z_WAITS), command == "SELL", "{said}");
        assert_eq!(
            now.offers_the_recheck(),
            says != Says::NotFound,
            "{command}, {says:?}"
        );
        assert_eq!(said.contains(STOPPED_TEXT), says == Says::NotFound);
        assert!(not_confirmed_in_status(pool).await);
    }
}

/// The page's button: the confirmation first, which changes nothing; then each of the three answers
/// in the page's words, through the same implementation (the actor on its row); then the refusal.
#[tokio::test]
async fn the_page_asks_first_and_then_says_the_answer() {
    let g = an_unconfirmed("SELL", Says::SomebodyElse).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    let older = server_number(pool, "older").await.expect("its number");
    let id = id_of(pool, "probed").await;
    let now = page(&g).await;
    let was = (ledger(pool).await, g.tax.last_chks());
    let (status, text) = now.press(id, false).await;
    assert_eq!(status, 200);
    assert!(
        text.contains(BUTTON) && text.contains("Нічого не відправляється в ДПС, лише запит."),
        "{text}"
    );
    assert_eq!((ledger(pool).await, g.tax.last_chks()), was);

    let (status, text) = now.press(id, true).await;
    assert_eq!(status, 200);
    assert!(
        text.contains("ДПС не підтверджує документ. Зверніться до підтримки."),
        "{text}"
    );
    assert_eq!(ledger(pool).await, was.0);
    let (actor, payload): (Option<String>, String) =
        sqlx::query_as("SELECT actor, event_payload_json FROM audit_log WHERE event_type = ?")
            .bind(REQUESTED)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(actor.is_some(), "the page's actor");
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["entrance"], "page");

    g.tax.show_as_latest(&older);
    let (status, text) = now.press(id, true).await;
    assert_eq!(status, 200);
    assert!(
        text.contains("ДПС ще не підтвердила документ. Шлюз питатиме сам."),
        "{text}"
    );
    assert_eq!(doc_state(pool, "probed").await, "SENT");

    let (status, text) = now.press(id, true).await;
    assert_eq!(status, 409);
    assert!(text.contains("Нічого не змінено."), "{text}");

    say(&g, Says::SomebodyElse);
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, RMR, "fixture");
    g.tax.show_as_latest(&own);
    let (status, text) = now.press(id, true).await;
    assert_eq!(status, 200);
    assert!(text.contains("ДПС підтвердила документ."), "{text}");
    assert!(!text.contains(SECOND_RECEIPT), "{text}");
    assert_eq!(doc_state(pool, "probed").await, "ACK");
}

/// The client had been told "rejected": the page's "confirmed" says there may be two receipts.
#[tokio::test]
async fn the_page_warns_of_a_second_receipt_after_a_reopened_request() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    reap(pool).await;
    g.tax.show_as_latest(&own);
    let now = page(&g).await;
    assert!(now.offers_the_recheck());
    let (status, text) = now.press(id_of(pool, "probed").await, true).await;
    assert_eq!(status, 200);
    let banner = format!("ДПС підтвердила документ. {SECOND_RECEIPT}");
    assert!(text.contains(&banner), "{text}");
}

/// `prro admin recheck-document` through the running service's control channel, with its exit codes:
/// a malformed id (64), not confirmed (65), confirmed (0), nothing to recheck (64).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_rechecks_through_the_running_service_with_its_exit_codes() {
    let g = an_unconfirmed("SELL", Says::SomebodyElse).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    let channel = open_channel(&g, runner(&g)).await;
    let malformed = ActionRequest::RecheckDocument {
        fiscal_number: FN.into(),
        document_id: "17".into(),
    };
    let said = run_command(&g.config_path, malformed, None).await;
    assert_eq!(said.exit_code, 64, "{said:?}");
    assert!(said.stderr[0].contains("--document"), "{said:?}");

    let asked = request(pool, "probed").await;
    let said = run_command(&g.config_path, asked.clone(), None).await;
    assert_said(&said, 65, "NOT_CONFIRMED", SOMEBODY_ELSE);
    g.tax.show_as_latest(&own);
    let said = run_command(&g.config_path, asked.clone(), None).await;
    assert_said(&said, 0, "CONFIRMED", &format!("server_fiscal_no={own} "));
    let said = run_command(&g.config_path, asked, None).await;
    assert_eq!(said.exit_code, 64, "{said:?}");
    assert!(
        said.stderr[0].contains("RECHECK_NOT_A_PROBE_ESCALATION"),
        "{said:?}"
    );
    channel.close().await;
    let actors: Vec<Option<String>> =
        sqlx::query_scalar("SELECT actor FROM audit_log WHERE event_type = ?")
            .bind(REQUESTED)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(actors, vec![None, None], "the command line's");
}

/// Not a receipt — nobody rings a Z again as a sale: "confirmed" says nothing more, on the page and
/// on the command line, though the request was reopened.
#[tokio::test]
async fn a_z_confirmed_with_its_request_reopened_warns_of_no_second_receipt() {
    for by_the_page in [false, true] {
        let g = an_unconfirmed(Z, Says::Empty).await;
        let pool = g.app.db();
        let own = server_number(pool, "probed").await.expect("its number");
        reap(pool).await;
        g.tax.show_as_latest(&own);
        if by_the_page {
            let id = id_of(pool, "probed").await;
            let (status, text) = page(&g).await.press(id, true).await;
            assert_eq!(status, 200);
            assert!(text.contains("ДПС підтвердила документ."), "{text}");
            assert!(!text.contains(SECOND_RECEIPT), "{text}");
        } else {
            assert_said(&recheck(&g).await, 0, "CONFIRMED", "document_state=");
        }
        let (_, payload) = &audit_rows(pool, REQUESTED).await[0];
        assert_eq!(payload["request_reopened"], true);
        assert_eq!(doc_state(pool, "probed").await, "ACK");
        assert_eq!(request_status(pool).await, "DONE");
    }
}

// ─── the inbox reaper beside the action ─────────────────────────────────────────

/// The recheck puts the document back to `SENT` between the reaper's read (the document in manual
/// reconciliation, its request open) and its write: the reaper leaves the request alone and writes
/// nothing, and the document is confirmed with it.
///
/// No hook: the move's transaction holds the write lock while the reaper reads what is committed —
/// the document still in manual reconciliation, nobody having ruled on it: skipped, with no
/// transaction of its own to race the move (before, it read "failed" there, and only its second
/// read under the lock saved the request).
#[tokio::test]
async fn the_reaper_leaves_the_request_of_a_document_put_back_under_it() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let own = server_number(pool, "probed").await.expect("its number");
    let id = id_of(pool, "probed").await;
    let mark = audit_mark(pool).await;
    let was = request_row(pool, "probed").await;
    let (holds, held) = tokio::sync::oneshot::channel();
    let moving = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let moved = return_probe_escalated_to_sent_tx(tx, id).await?;
            holds.send(()).expect("the reaper waits");
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            Ok(moved)
        })
    });
    let reaping = async {
        held.await.expect("the lock is held");
        inbox_reaper::sweep(pool, None).await
    };
    let (moved, swept) = tokio::join!(moving, reaping);
    assert!(moved.expect("the move"));
    let swept = swept.expect("a sweep");
    assert_eq!(
        (swept.in_flight_skipped, swept.failed_terminalised),
        (1, 0),
        "{swept:?}"
    );
    assert_eq!(request_row(pool, "probed").await, was);
    assert_eq!(audit_since(pool, mark).await, vec![], "no reaper row");

    g.tax.show_as_latest(&own);
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    assert_eq!(request_status(pool).await, "DONE");
    prro::db::invariant_scan::assert_clean(pool).await;
}

// ─── 10. the one move ───────────────────────────────────────────────────────────

/// The move itself, without the action's check in front of it: `true` and `SENT` for a document in
/// manual reconciliation; `false` and nothing written for one in another state, for one a ruling
/// took out of the chain, and for none.
#[tokio::test]
async fn the_move_takes_only_a_document_in_manual_reconciliation_still_in_the_chain() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let step = |id: DocumentId| async move {
        with_immediate(pool, move |tx| {
            Box::pin(async move { Ok(return_probe_escalated_to_sent_tx(tx, id).await?) })
        })
        .await
        .expect("a transaction")
    };
    let probed = id_of(pool, "probed").await;

    let was = ledger(pool).await;
    assert!(!step(id_of(pool, "older").await).await, "an ACK document");
    assert!(!step(DocumentId::from_bytes([0xAB; 16])).await, "none");
    supersede(pool, "probed").await;
    assert!(!step(probed).await, "a superseded document");
    assert_eq!(doc_state(pool, "probed").await, RMR);
    sqlx::query("UPDATE fiscal_documents SET chain_superseded_at = NULL WHERE document_id = ?")
        .bind(probed.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(ledger(pool).await, was);

    let row = row_of(pool, "probed").await;
    assert!(step(probed).await);
    let moved = row_of(pool, "probed").await;
    let changed: Vec<&String> = row
        .iter()
        .zip(&moved)
        .filter(|(a, b)| a != b)
        .map(|(a, _)| &a.0)
        .collect();
    assert_eq!(changed, ["state"], "nothing but the state is written");
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!(probes(pool).await, 1, "the move asks nobody");
}

/// The reopening itself, without the action's check in front of it: a `REJECTED` request only, and
/// that document's only. Then the state no product path makes — a document with no request row at
/// all (deleted by hand): there is nothing to do about it.
#[tokio::test]
async fn the_reopening_takes_only_a_rejected_request() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    let step = |id: DocumentId| async move {
        with_immediate(pool, move |tx| {
            Box::pin(async move { Ok(reopen_reaped_request_tx(tx, id).await?) })
        })
        .await
        .expect("a transaction")
    };
    let probed = id_of(pool, "probed").await;
    for status in ["NEW", "PROCESSING", "DONE", "ERROR"] {
        sqlx::query("UPDATE ingress_inbox SET status = ? WHERE idempotency_key = 'probed'")
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
        assert!(!step(probed).await, "{status}");
        assert_eq!(request_status(pool).await, status);
    }
    sqlx::query("UPDATE ingress_inbox SET status = 'REJECTED'")
        .execute(pool)
        .await
        .unwrap();
    assert!(!step(DocumentId::from_bytes([0xAB; 16])).await, "none");
    assert!(step(probed).await);
    assert_eq!(request_status(pool).await, "PROCESSING");
    assert_eq!(
        request_row(pool, "older").await.0,
        "REJECTED",
        "another's request"
    );

    sqlx::query("DELETE FROM ingress_inbox WHERE idempotency_key = 'probed'")
        .execute(pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        recheck_request(&mut conn, probed).await.unwrap(),
        RecheckRequest::LeftAsItIs
    );
}

/// The move is not an edge of the whitelist: out of manual reconciliation it still allows nothing.
#[test]
fn the_whitelist_still_has_no_edge_out_of_manual_reconciliation() {
    for to in DocState::ALL {
        assert!(
            !allowed_transition(DocState::RequiresManualReconciliation, *to),
            "{to:?}"
        );
    }
}

// ─── what a person is shown where nothing can be asked ──────────────────────────

/// The admin UI without the service (no action runner): the page still names the document and what the
/// tax service answered, and offers no button nobody would serve.
#[tokio::test]
async fn without_the_service_the_page_names_the_document_and_offers_no_recheck() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let own = server_number(g.app.db(), "probed")
        .await
        .expect("its number");
    assert!(page(&g).await.offers_the_recheck(), "fixture");
    let state = prro::admin_ui::AdminUiState::with_clock(
        g.app.db().clone(),
        g.app.db_secure().clone(),
        None,
        admin_ui_common::BOUND.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    );
    let router = prro::admin_ui::router(state);
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let r = send(&router, get(&page_path(), Some(&cookie))).await;
    assert_eq!(r.status.as_u16(), 200);
    let now = Page {
        router,
        cookie,
        csrf,
        body: r.body,
    };
    let said = now.says();
    assert!(said.contains("Дії недоступні"), "fixture: {said}");
    let line = format!("Документ № {own} (продаж) шлюз не зміг підтвердити в ДПС (");
    assert!(said.contains(&line), "{said}");
    assert!(
        !now.offers_the_recheck(),
        "a page without the service offers the recheck: {said}"
    );
}

/// The command line's refusal says in words why the document cannot be rechecked now, and names the
/// register's mode.
#[tokio::test]
async fn the_command_lines_refusal_says_why_in_words() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    for (mode, why) in [
        ("BLOCKED", "the register is BLOCKED"),
        (
            "GOING_ONLINE",
            "the register is GOING_ONLINE, not ONLINE — the gateway cannot ask the tax service \
             about this document now",
        ),
    ] {
        set_mode(pool, mode).await;
        let said = recheck(&g).await;
        assert_eq!(said.exit_code, 64, "{said:?}");
        assert!(
            said.stderr.iter().any(|l| l.contains(why)),
            "{mode}: the refusal does not say why: {said:?}"
        );
    }
}

/// The tax service names a NEWER document of ours that is not our latest one: it proves nothing
/// about this one, which rests `SENT`. The person is told so — not that the tax service gave no
/// answer.
#[tokio::test]
async fn a_newer_document_that_is_not_our_latest_is_told_as_such() {
    let g = an_unconfirmed("SELL", Says::Empty).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SELL", "newer", CASH_SALE).await;
    issue_online(&g, CASHIER_A, "SELL", "newest", CASH_SALE).await;
    let newer = server_number(pool, "newer").await.expect("its number");
    g.tax.show_as_latest(&newer);
    let said = recheck(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_said(&said, 0, "NOT_YET", "reason=SUPERSEDED ");
}
