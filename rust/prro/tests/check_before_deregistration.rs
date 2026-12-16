//! `check-before-deregistration` — the READ-ONLY check "may this register be taken off the tax
//! service's books?" (Order 317, section III point 2), through both entrances: the command line
//! (through the running service's control channel, and by itself with the service stopped) and
//! the maintenance page's «Перевірити перед зняттям з обліку».
//!
//! - a clean closed register → "can" (exit 0): the tax service's latest document is our Z report,
//!   by its number or by its content;
//! - each blocking condition alone → "not yet" (exit 65), naming that line, on the page too;
//! - the tax service unreachable → "not known" (exit 75);
//! - without a loaded cashier key → "not yet", and the tax service is not asked;
//! - nothing is mutated: the ledger tables and the journal are the same before and after, and the
//!   scripted tax service was asked only `statusRro` and `lastChk` — no document sent;
//! - a test register is asked at its test address only; a production register is never asked at
//!   a test address (the routing every command uses refuses it).
//!
//! The tax service is the scripted double in the service's registry (a closed local port for the
//! command line with the service stopped); the cashier key is the repository's loadable test key
//! (`prro_crypto/tests/fixtures/test_key40a0.pfx`).

mod admin_ui_common;
mod common;
mod operator_actions_common;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use admin_ui_common::{get, post, send, Resp};
use common::scripted_dps::{DpsCall, ScriptedDps};
use operator_actions_common::*;
use prro::operator_actions::{run_command, ActionReport, ActionRequest};
use prro::transports::dps::dto::{CheckAck, StatusSnapshot};
use prro::transports::dps::error::DpsError;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

const TEST_KEY: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.pfx");
const TEST_CERT: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.cer");
const PASSWORD: &str = "password";
const TEST_CERT_DER: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/SELF_SIGNED_ENC_6929.cer"
));

const TAG: &str = "ADMIN_CHECK_BEFORE_DEREGISTRATION";
/// The command line's last line.
const NOTE: &str = "ADMIN_CHECK_BEFORE_DEREGISTRATION NOTE the gateway does not know whether the \
     application to cancel the register's registration was filed, nor any document another \
     program issued on this register";
/// The page's last line.
const NOT_KNOWN_UA: &str = "Шлюз не знає, чи подано заяву про скасування реєстрації каси, і не \
     бачить документів, які на цій касі видала інша програма.";

// ───────────────────────────── the stand ─────────────────────────────

/// The register's cashier with the loadable test key, through `prro admin add-operator`, before
/// the service starts — so the registry holds the register's binding.
fn add_test_cashier(stand: &Stand) {
    let keys = stand.dir.path().join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    let key = keys.join("cashier.pfx");
    std::fs::write(&key, TEST_KEY).unwrap();
    std::fs::write(keys.join("cashier.cer"), TEST_CERT).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args([
            "admin",
            "add-operator",
            "--config",
            stand.config_path.to_str().unwrap(),
            "--inn",
            "1111111111",
            "--name",
            "Cashier",
            "--key-path",
            key.to_str().unwrap(),
            "--fn",
            FN,
        ])
        .env("RUST_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{PASSWORD}\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "add-operator: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn set_shift(pool: &SqlitePool, shift_state: &str) {
    sqlx::query("UPDATE node_state SET shift_state = ? WHERE fiscal_number = ?")
        .bind(shift_state)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_seed(pool: &SqlitePool, seed: [u8; 32]) {
    sqlx::query("UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?")
        .bind(&seed[..])
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// A document of the register at `lnd`: its kind and state; `offline` — its offline number (a
/// document issued offline); `sfn` — the tax service's number.
async fn doc(
    pool: &SqlitePool,
    lnd: i64,
    doc_type: &str,
    state: &str,
    offline: Option<i64>,
    sfn: Option<&str>,
) {
    let id = u8::try_from(lnd).unwrap();
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, offline_fiscal_no, server_fiscal_no) \
         VALUES (?, ?, ?, ?, ?, ?, 'b', 't', ?, '2026-12-15T10:00:00Z', '{}', ?, ?, ?)",
    )
    .bind(&[id; 16][..])
    .bind(&[0x40 | id; 16][..])
    .bind(FN)
    .bind(lnd)
    .bind(doc_type)
    .bind(state)
    .bind(if offline.is_some() {
        "OFFLINE"
    } else {
        "ONLINE"
    })
    .bind(&[0u8; 32][..])
    .bind(offline)
    .bind(sfn)
    .execute(pool)
    .await
    .unwrap();
}

/// A register that may be taken off the books: ONLINE, its shift closed, its cashier's key, and a
/// delivered history — a shift open, a sale, the Z report (lnd 12, `SFN-12`), all accepted.
async fn clean() -> Stand {
    let stand = stand(true).await;
    set_shift(&stand.pool, "CLOSED").await;
    add_test_cashier(&stand);
    doc(&stand.pool, 10, "SHIFT_OPEN", "ACK", None, Some("SFN-10")).await;
    doc(&stand.pool, 11, "SELL", "ACK", None, Some("SFN-11")).await;
    doc(&stand.pool, 12, "Z_REPORT", "ACK", None, Some("SFN-12")).await;
    stand
}

// ───────────────────────────── the tax service ─────────────────────────────

fn scripted() -> Arc<ScriptedDps> {
    Arc::new(ScriptedDps::new(
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ))
}

fn status(open_shift: bool, online: bool) -> Result<StatusSnapshot, DpsError> {
    Ok(StatusSnapshot {
        open_shift,
        online,
        last_signer: "cashier".into(),
    })
}

fn latest(id: &str, data_sign: Vec<u8>) -> Result<CheckAck, DpsError> {
    Ok(CheckAck {
        id: id.into(),
        id_sign: Vec::new(),
        data_sign,
    })
}

struct StubRawSigner;
impl RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// `xml` as the tax service returns a document: an attached CMS around it.
fn signed(xml: &str) -> Vec<u8> {
    let signer = StubRawSigner;
    CmsSigner {
        cert_der: TEST_CERT_DER,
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
    .cms_der
}

/// A Z report of this register, No. `z_no`.
fn z_xml(z_no: u32) -> String {
    format!(
        "<RQ V='1'><DAT FN='{FN}' TN='12345678' DI='9' ZN='{z_no}' V='1'><Z NO='{z_no}'></Z>\
         <TS>20261215200000</TS></DAT><MAC>ab</MAC></RQ>"
    )
}

/// A request for offline codes of this register (`<C T="112">`) — not a Z report.
const CODE_REQUEST_XML: &str = "<RQ V='1'><DAT FN='4000000077' TN='12345678' DI='0' V='1'>\
     <C T='112'></C><TS>20261215210000</TS></DAT></RQ>";

/// The tax service of a register that may go: no shift open, online, its latest document our Z
/// report `SFN-12`.
fn in_order(dps: &ScriptedDps) {
    dps.push_status(status(false, true));
    dps.push_last(latest("SFN-12", Vec::new()));
}

// ───────────────────────────── both entrances ─────────────────────────────

/// The ledger tables and the journal, every column of every row, in insertion order.
const TABLES: [&str; 8] = [
    "fiscal_documents",
    "node_state",
    "shifts",
    "offline_sessions",
    "offline_codes",
    "delivery_reservation",
    "chain_seed_transitions",
    "audit_log",
];

async fn snapshot(pool: &SqlitePool) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for table in TABLES {
        let columns: Vec<String> =
            sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .fetch_all(pool)
                .await
                .unwrap();
        assert!(!columns.is_empty(), "{table}");
        let row = columns
            .iter()
            .map(|c| format!("quote(\"{c}\")"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let rows: Vec<String> =
            sqlx::query_scalar(&format!("SELECT {row} FROM {table} ORDER BY rowid"))
                .fetch_all(pool)
                .await
                .unwrap();
        out.push((table.to_string(), rows));
    }
    out
}

/// The two snapshots are the same — else the first changed row of each changed table is named.
fn assert_unchanged(before: &[(String, Vec<String>)], after: &[(String, Vec<String>)]) {
    let mut changed = Vec::new();
    for ((table, b), (_, a)) in before.iter().zip(after) {
        if a != b {
            let at = (0..a.len().max(b.len()))
                .find(|i| a.get(*i) != b.get(*i))
                .unwrap_or(0);
            changed.push(format!(
                "{table} ({} rows -> {} rows), row {at}: {:?} -> {:?}",
                b.len(),
                a.len(),
                b.get(at),
                a.get(at)
            ));
        }
    }
    assert!(changed.is_empty(), "assertion: written: {changed:?}");
}

/// What the two entrances answered, and what the runs left behind.
struct Both {
    /// The command line, through the running service's control channel.
    cli: ActionReport,
    /// The page's confirmed POST.
    page: Resp,
    before: Vec<(String, Vec<String>)>,
    after: Vec<(String, Vec<String>)>,
    /// What the tax service was asked.
    calls: Vec<DpsCall>,
    status_calls: usize,
}

fn request() -> ActionRequest {
    ActionRequest::CheckBeforeDeregistration {
        fiscal_number: FN.into(),
    }
}

/// The check through the command line (the running service's control channel), then through the
/// page's button (confirmed); `answer` scripts the tax service before each.
async fn both(stand: &Stand, answer: fn(&ScriptedDps)) -> Both {
    let dps = scripted();
    let service = Service::start_with_dps(stand, true, dps.clone()).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    let before = snapshot(&stand.pool).await;
    answer(&dps);
    let cli = run_command(&stand.config_path, request(), None).await;
    answer(&dps);
    let page = send(
        &router,
        post(
            &format!("/kasa/{FN}/obsluhovuvannia/check-before-deregistration"),
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("confirm", "1")],
        ),
    )
    .await;
    let after = snapshot(&stand.pool).await;
    let (calls, status_calls) = (dps.calls(), dps.status_calls());
    service.stop().await;
    Both {
        cli,
        page,
        before,
        after,
        calls,
        status_calls,
    }
}

impl Both {
    /// Nothing written, nothing sent: the tables are as they were, and the tax service was asked
    /// `statusRro` and `lastChk` `asked` times each — nothing else.
    fn assert_read_only(&self, asked: usize) {
        assert_unchanged(&self.before, &self.after);
        assert_eq!(self.status_calls, asked, "statusRro once per entrance");
        assert_eq!(self.calls.len(), asked, "{:?}", self.calls);
        assert!(
            self.calls.iter().all(|c| matches!(c, DpsCall::LastChk(_))),
            "only lastChk on the call log, nothing sent: {:?}",
            self.calls
        );
    }

    /// "Not yet": the command line prints `line` and names `blocking` in its verdict (exit 65);
    /// the page shows the verdict first naming `labels`, then `item` among its lines.
    fn assert_not_yet(&self, line: &str, blocking: &str, labels: &str, item: &str) {
        let out = &self.cli.stdout;
        assert_eq!(self.cli.exit_code, 65, "{:#?}", self.cli);
        assert!(out.iter().any(|l| l == line), "{line}\n{out:#?}");
        assert_eq!(
            out[out.len() - 2],
            format!("{TAG} VERDICT NOT yet — blocking: {blocking}"),
            "{out:#?}"
        );
        assert_eq!(out.last().unwrap(), NOTE);
        self.assert_page(
            "warn",
            &format!("Знімати касу з обліку ще НЕ можна. Заважає: {labels}."),
            item,
        );
    }

    /// The page: 200, the verdict banner first, then `item` among the lines, the last line what
    /// the gateway cannot know, and the command line's printout under them.
    fn assert_page(&self, tone: &str, banner: &str, item: &str) {
        let body = &self.page.body;
        assert_eq!(self.page.status.as_u16(), 200, "{body}");
        let banner = format!("<p class=\"banner {tone}\" role=\"alert\">{banner}</p>");
        let at_banner = body
            .find(&banner)
            .unwrap_or_else(|| panic!("{banner}\n{body}"));
        let at_item = body
            .find(&format!("<li>{item}</li>"))
            .unwrap_or_else(|| panic!("{item}\n{body}"));
        assert!(at_banner < at_item, "the verdict first: {body}");
        assert!(
            body.contains(&format!("<li>{NOT_KNOWN_UA}</li></ul>")),
            "the last line says what the gateway cannot know: {body}"
        );
        assert!(body.contains(&format!("{TAG} VERDICT")), "{body}");
    }
}

// ───────────────────────────── can ─────────────────────────────

/// A clean closed register: every line passes, the latest document is our Z report by its number
/// — "can" (exit 0) on the command line, and the page says so first, line by line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_closed_register_can_be_deregistered() {
    let stand = clean().await;
    let done = both(&stand, in_order).await;
    assert_eq!(done.cli.exit_code, 0, "{:#?}", done.cli);
    assert_eq!(
        done.cli.stdout,
        vec![
            format!(
                "{TAG} fiscal_number={FN} endpoint=unknown — read-only: nothing is written, no \
                 document is sent"
            ),
            "  register and key: ok — known; the cashier key is loaded".to_string(),
            "  mode: ok — ONLINE".to_string(),
            "  shift (here): ok — closed; the last Z report delivered here: lnd 12".to_string(),
            "  delivery: ok — none in flight or awaiting a ruling".to_string(),
            "  documents in flight: ok — none (3 documents here, 3 issued)".to_string(),
            "  offline documents: ok — none undelivered".to_string(),
            "  offline sessions and notices: ok — none open; every offline notice delivered (0 \
             BEGIN, 0 END)"
                .to_string(),
            "  manual reconciliation: ok — none".to_string(),
            "  Z reports: ok — 1 here, every one delivered".to_string(),
            "  shift (tax service): ok — closed".to_string(),
            "  offline (tax service): ok — online".to_string(),
            "  latest document (tax service): ok — our Z report SFN-12 (lnd 12), matched by number"
                .to_string(),
            format!(
                "{TAG} VERDICT can be deregistered — everything this gateway issued is delivered"
            ),
            NOTE.to_string(),
        ]
    );
    assert!(done.cli.stderr.is_empty(), "{:#?}", done.cli);
    done.assert_page(
        "ok",
        "Касу можна знімати з обліку: усе, що видав цей шлюз, доставлено до ДПС.",
        "Останній документ у ДПС: гаразд",
    );
    for item in [
        "Каса і ключ касира: гаразд",
        "Режим каси: гаразд",
        "Зміна в шлюзі: гаразд",
        "Z-звіти: гаразд",
        "Зміна в ДПС: гаразд",
    ] {
        assert!(
            done.page.body.contains(&format!("<li>{item}</li>")),
            "{item}: {}",
            done.page.body
        );
    }
    done.assert_read_only(2);
}

/// The latest document is ours by its CONTENT (its signed content hashes to our chain seed —
/// as the adoption compares it) under an id we never learned, and it is a Z report: "can".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_latest_z_report_ours_by_content_can_go() {
    let stand = clean().await;
    set_seed(&stand.pool, Sha256::digest(z_xml(3).as_bytes()).into()).await;
    let done = both(&stand, |dps| {
        dps.push_status(status(false, true));
        dps.push_last(latest("Z-3-ID", signed(&z_xml(3))));
    })
    .await;
    assert_eq!(done.cli.exit_code, 0, "{:#?}", done.cli);
    assert!(
        done.cli.stdout.iter().any(|l| l
            == "  latest document (tax service): ok — our Z report No. 3 (Z-3-ID), matched by \
                content"),
        "{:#?}",
        done.cli
    );
    done.assert_page(
        "ok",
        "Касу можна знімати з обліку: усе, що видав цей шлюз, доставлено до ДПС.",
        "Останній документ у ДПС: гаразд",
    );
    done.assert_read_only(2);
}

// ───────────────────────────── not yet: each condition alone ─────────────────────────────

/// The shift is open here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_shift_blocks() {
    let stand = clean().await;
    set_shift(&stand.pool, "OPENED").await;
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        "  shift (here): blocks (DEREG_SHIFT_OPEN): the register's shift is OPENED here — close \
         the shift with a Z report first",
        "shift (here)",
        "Зміна в шлюзі",
        "Зміна в шлюзі: зміна не закрита — спершу закрийте її Z-звітом",
    );
    done.assert_read_only(2);
}

/// A document issued offline has not reached the tax service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undelivered_offline_document_blocks() {
    let stand = clean().await;
    doc(&stand.pool, 13, "SELL", "OFFLINE_LOCAL_ACK", Some(1), None).await;
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        "  offline documents: blocks (DEREG_OFFLINE_BACKLOG): 1 document(s) issued offline have \
         not reached the tax service yet (the first: lnd 13) — go-online and let them be \
         delivered",
        "offline documents",
        "Офлайн-документи",
        "Офлайн-документи: не дійшли до ДПС: 1 (перший — № 13) — поверніть касу онлайн і \
         дочекайтеся їх передачі",
    );
    done.assert_read_only(2);
}

/// A Z report issued offline has not reached the tax service: the offline backlog AND the Z
/// reports block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undelivered_z_report_blocks() {
    let stand = clean().await;
    doc(
        &stand.pool,
        13,
        "Z_REPORT",
        "OFFLINE_LOCAL_ACK",
        Some(2),
        None,
    )
    .await;
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        "  Z reports: blocks (DEREG_Z_UNDELIVERED): 1 Z report(s) here are not delivered (the \
         first: lnd 13, OFFLINE_LOCAL_ACK) — let them be delivered or resolve them first",
        "offline documents, Z reports",
        "Офлайн-документи; Z-звіти",
        "Z-звіти: не доставлено Z-звітів: 1 (перший — № 13) — дочекайтеся їх передачі",
    );
    done.assert_read_only(2);
}

/// An offline session is open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_offline_session_blocks() {
    let stand = clean().await;
    sqlx::query(
        "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'OPEN', '2026-12-15T10:00:00Z')",
    )
    .bind(&[0x5Au8; 16][..])
    .bind(FN)
    .execute(&stand.pool)
    .await
    .unwrap();
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        "  offline sessions and notices: blocks (DEREG_OFFLINE_SESSION_OPEN): an offline \
         session of the register is OPEN — go-online and let its documents and its END notice \
         be delivered",
        "offline sessions and notices",
        "Офлайн-сесії та повідомлення про офлайн",
        "Офлайн-сесії та повідомлення про офлайн: каса в офлайн-сесії — поверніть її онлайн і \
         дочекайтеся передачі офлайн-документів",
    );
    done.assert_read_only(2);
}

/// An offline session's BEGIN reached the tax service and its END did not: the offline notices
/// are not all delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offline_session_without_its_end_notice_blocks() {
    let stand = clean().await;
    doc(
        &stand.pool,
        13,
        "OFFLINE_SESSION_BEGIN",
        "ACK",
        Some(1),
        None,
    )
    .await;
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        "  offline sessions and notices: blocks (DEREG_OFFLINE_NOTICES_UNDELIVERED): 1 offline \
         session(s) whose BEGIN the tax service took have no END it took, so it may still count \
         the register offline — let them be delivered first",
        "offline sessions and notices",
        "Офлайн-сесії та повідомлення про офлайн",
        "Офлайн-сесії та повідомлення про офлайн: офлайн-сесій, про завершення яких ДПС не \
         отримала повідомлення: 1 — спершу мають дійти всі повідомлення про офлайн",
    );
    done.assert_read_only(2);
}

/// An issued document is held for manual reconciliation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_in_manual_reconciliation_blocks() {
    let stand = clean().await;
    doc(
        &stand.pool,
        13,
        "SELL",
        "REQUIRES_MANUAL_RECONCILIATION",
        None,
        Some("SFN-13"),
    )
    .await;
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        "  manual reconciliation: blocks (DEREG_MANUAL_RECONCILIATION): 1 issued document(s) are \
         held for manual reconciliation (the first: lnd 13, SELL) — settle them first",
        "manual reconciliation",
        "Ручна звірка",
        "Ручна звірка: на ручній звірці: 1 (перший — № 13, продаж) — спершу ухваліть рішення \
         щодо них",
    );
    done.assert_read_only(2);
}

/// A held document (a send whose outcome awaits the operator's ruling): the register is stopped,
/// the delivery fence is up, the document is in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_document_blocks() {
    let stand = clean().await;
    seed_pending(&stand.pool).await;
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        "  delivery: blocks (DEREG_DELIVERY_PENDING): a document of the register is on its way to \
         the tax service or awaits the operator's ruling — resolve it first (check-held / \
         resolve-operator-pending)",
        "mode, delivery, documents in flight",
        "Режим каси; Відправка документів; Документи в дорозі",
        "Відправка документів: документ відправляється або чекає рішення — спершу завершіть \
         його (розділ «Утримані документи»)",
    );
    for line in [
        "  mode: blocks (DEREG_NODE_MODE): the register is STOP_MODE (stopped for a person) — \
         settle the cause and lift the stop first (resolve-operator-pending / reset-stop-mode)",
        &format!(
            "  documents in flight: blocks (DEREG_DOCUMENT_IN_FLIGHT): document lnd {HELD_LND} \
             (SELL, SENDING) is still in progress — let it finish or resolve it first"
        ),
    ] {
        assert!(
            done.cli.stdout.iter().any(|l| l == line),
            "{line}\n{:#?}",
            done.cli
        );
    }
    done.assert_read_only(2);
}

/// Check 4's line when it blocks, on the command line and on the page.
const DELIVERY_LINE: &str = "  delivery: blocks (DEREG_DELIVERY_PENDING): a document of the \
     register is on its way to the tax service or awaits the operator's ruling — resolve it first \
     (check-held / resolve-operator-pending)";
const DELIVERY_ITEM: &str = "Відправка документів: документ відправляється або чекає рішення — \
     спершу завершіть його (розділ «Утримані документи»)";

/// The delivery fence ALONE: a delivery awaiting a ruling survived while the register's node
/// state was lost — so nothing points at it. The service's start repairs that (the reservation
/// pass restores the node's pointer, `boot_phase::reconstruct_lost_node_state`), but only the
/// SERVICE's start runs it (`App::boot` does not): the command line with the service stopped, and
/// the page before that repair, read the database as it is. The delivery line blocks on the fence
/// alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivery_awaiting_a_ruling_blocks_with_no_node_pointing_at_it() {
    let stand = clean().await;
    seed_pending(&stand.pool).await;
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    const BLOCKING: &str = "mode, delivery, documents in flight";

    // With the service stopped (a closed tax-service port: what is read here still decides).
    let alone = run_command(&stand.config_path, request(), None).await;
    assert_eq!(alone.exit_code, 65, "{alone:#?}");
    assert!(
        alone.stdout.iter().any(|l| l == DELIVERY_LINE),
        "{alone:#?}"
    );
    assert_eq!(
        alone.stdout[alone.stdout.len() - 2],
        format!("{TAG} VERDICT NOT yet — blocking: {BLOCKING}")
    );

    // Through the running service's control channel, and the page.
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        DELIVERY_LINE,
        BLOCKING,
        "Режим каси; Відправка документів; Документи в дорозі",
        DELIVERY_ITEM,
    );
    assert!(
        done.cli.stdout.iter().any(|l| l
            == "  mode: blocks (DEREG_NO_NODE_STATE): the register's node state is missing while \
                its ledger has documents — start the service: it rebuilds the node state from \
                the ledger"),
        "{:#?}",
        done.cli
    );
    done.assert_read_only(2);
}

/// The node's pointer ALONE: the node points at a delivery while no reservation is in the fence.
/// No writer leaves that state (`authorize_submission` sets the pointer and the fence in one
/// transaction; `apply_outcome` and `complete_operator_pending` clear both in one) — it is read
/// anyway, as the adoption reads it (`adopt.rs`, L1), so that a pointer the fence does not
/// confirm is never reported as "nothing in flight".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_node_pointing_at_a_delivery_blocks_alone() {
    let stand = clean().await;
    sqlx::query(
        "UPDATE node_state SET active_delivery_reservation_id = \
         X'01010101010101010101010101010101' WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(&stand.pool)
    .await
    .unwrap();
    let done = both(&stand, in_order).await;
    done.assert_not_yet(
        DELIVERY_LINE,
        "delivery",
        "Відправка документів",
        DELIVERY_ITEM,
    );
    done.assert_read_only(2);
}

/// The tax service reports a shift open on the register.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shift_open_at_the_tax_service_blocks() {
    let stand = clean().await;
    let done = both(&stand, |dps| {
        dps.push_status(status(true, true));
        dps.push_last(latest("SFN-12", Vec::new()));
    })
    .await;
    done.assert_not_yet(
        "  shift (tax service): blocks (DEREG_SHIFT_OPEN_ON_SERVER): the tax service reports a \
         shift open on this register — close the shift with a Z report",
        "shift (tax service)",
        "Зміна в ДПС",
        "Зміна в ДПС: у ДПС відкрита зміна цієї каси — закрийте її Z-звітом",
    );
    done.assert_read_only(2);
}

/// The tax service reports the register offline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_register_offline_at_the_tax_service_blocks() {
    let stand = clean().await;
    let done = both(&stand, |dps| {
        dps.push_status(status(false, false));
        dps.push_last(latest("SFN-12", Vec::new()));
    })
    .await;
    done.assert_not_yet(
        "  offline (tax service): blocks (DEREG_OFFLINE_ON_SERVER): the tax service reports the \
         register offline — an offline session is not finished there (its END notice not \
         delivered)",
        "offline (tax service)",
        "Офлайн у ДПС",
        "Офлайн у ДПС: ДПС вважає касу офлайн — офлайн-сесію в ДПС не завершено",
    );
    done.assert_read_only(2);
}

/// The tax service's latest document is not ours (another program's Z report): the register
/// worked elsewhere — `adopt-register` is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_latest_document_not_ours_blocks() {
    let stand = clean().await;
    let done = both(&stand, |dps| {
        dps.push_status(status(false, true));
        dps.push_last(latest("WC-1", signed(&z_xml(41))));
    })
    .await;
    done.assert_not_yet(
        "  latest document (tax service): blocks (DEREG_LATEST_NOT_OURS): the tax service's \
         latest document (WC-1, Z(NO=41)) is not one this gateway issued — the register worked \
         in another program: settle that program's documents there, or take the register back \
         with adopt-register",
        "latest document (tax service)",
        "Останній документ у ДПС",
        "Останній документ у ДПС: останній документ у ДПС (WC-1) видав не цей шлюз — касою \
         працювали в іншій програмі: завершіть роботу в ній або прийміть касу заново \
         (adopt-register)",
    );
    done.assert_read_only(2);
}

/// The tax service's latest document is ours (by content: a request for offline codes made after
/// the Z report) but not a Z report: a Z report is needed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_latest_document_ours_but_not_a_z_report_blocks() {
    let stand = clean().await;
    set_seed(
        &stand.pool,
        Sha256::digest(CODE_REQUEST_XML.as_bytes()).into(),
    )
    .await;
    let done = both(&stand, |dps| {
        dps.push_status(status(false, true));
        dps.push_last(latest("CR-1", signed(CODE_REQUEST_XML)));
    })
    .await;
    done.assert_not_yet(
        "  latest document (tax service): blocks (DEREG_LATEST_NOT_Z): the tax service's latest \
         document (CR-1) is ours, but it is not a Z report (C(T=112)) — close the shift with a Z \
         report",
        "latest document (tax service)",
        "Останній документ у ДПС",
        "Останній документ у ДПС: останній документ у ДПС (CR-1) — наш, але не Z-звіт — \
         закрийте зміну Z-звітом",
    );
    done.assert_read_only(2);
}

/// Without a loaded cashier key the tax service cannot be asked on the register's behalf: the
/// first line blocks, the tax service's lines are not evaluated, and nothing is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_loaded_key_nothing_is_asked() {
    let stand = stand(true).await;
    set_shift(&stand.pool, "CLOSED").await;
    let done = both(&stand, |_| {}).await;
    done.assert_not_yet(
        "  register and key: blocks (DEREG_NO_OPERATOR_KEY): the service has no loaded cashier \
         key for this register — the tax service cannot be asked on its behalf; add or renew \
         the cashier's key (add-operator / renew-operator-key)",
        "register and key",
        "Каса і ключ касира",
        "Каса і ключ касира: ключ касира не завантажено — служба не може запитати ДПС від імені \
         каси; додайте або оновіть ключ касира",
    );
    assert!(
        done.cli
            .stdout
            .iter()
            .any(|l| l == "  latest document (tax service): not evaluated — no loaded cashier key"),
        "{:#?}",
        done.cli
    );
    assert!(
        done.page
            .body
            .contains("<li>Останній документ у ДПС: не перевірено</li>"),
        "{}",
        done.page.body
    );
    done.assert_read_only(0);
}

// ───────────────────────────── not known ─────────────────────────────

/// The tax service cannot be reached: nothing here blocks, so the verdict is "not known" — its
/// own exit code (75), and the page says to try later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_tax_service_is_not_known() {
    let stand = clean().await;
    let done = both(&stand, |dps| {
        dps.push_status(Err(DpsError::Transport("connection refused".into())));
        dps.push_last(Err(DpsError::Transport("connection refused".into())));
    })
    .await;
    let out = &done.cli.stdout;
    assert_eq!(done.cli.exit_code, 75, "{:#?}", done.cli);
    assert!(
        out.iter().any(|l| l.starts_with(
            "  shift (tax service): not answered (TRANSPORT): the tax service could not be \
             reached (statusRro: "
        ) && l.ends_with(") — try again later")),
        "{out:#?}"
    );
    assert!(
        out.iter()
            .any(|l| l == "  offline (tax service): not evaluated — statusRro not answered"),
        "{out:#?}"
    );
    assert_eq!(
        out[out.len() - 2],
        format!("{TAG} VERDICT not known — the tax service could not be asked (TRANSPORT)")
    );
    assert_eq!(out.last().unwrap(), NOTE);
    done.assert_page(
        "bad",
        "Невідомо, чи можна знімати касу з обліку: ДПС зараз недоступна — спробуйте пізніше.",
        "Зміна в ДПС: ДПС зараз недоступна — спробуйте пізніше.",
    );
    done.assert_read_only(2);
}

// ───────────────────────────── the command line with the service stopped ─────────────────────────────

/// With the service stopped the command runs by itself, at the address the routing gives the
/// register (here a closed local port): not known, exit 75, the address named. The ledger is
/// untouched; the journal gains one row that is not the check's — the channel opener every
/// command run with the service stopped shares (`supervisor::open_dps_channel`) records the
/// address it could not reach (`SUPERVISOR_DPS_UNREACHABLE_AT_BOOT`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_alone_names_the_address_it_asked() {
    let stand = clean().await;
    let before = snapshot(&stand.pool).await;
    let report = run_command(&stand.config_path, request(), None).await;
    assert_eq!(report.exit_code, 75, "{report:#?}");
    assert_eq!(
        report.stdout[0],
        format!(
            "{TAG} fiscal_number={FN} endpoint=http://127.0.0.1:9 — read-only: nothing is \
             written, no document is sent"
        )
    );
    assert_eq!(report.stdout.last().unwrap(), NOTE);
    let after = snapshot(&stand.pool).await;
    let ledger = |s: &[(String, Vec<String>)]| s[..s.len() - 1].to_vec();
    assert_unchanged(&ledger(&before), &ledger(&after));
    let (journal_before, journal_after) = (&before.last().unwrap(), &after.last().unwrap());
    assert_eq!(journal_before.0, "audit_log");
    assert_eq!(
        journal_after.1[..journal_before.1.len()],
        journal_before.1[..],
        "no journal row changed"
    );
    let added = &journal_after.1[journal_before.1.len()..];
    assert_eq!(added.len(), 1, "{added:?}");
    assert!(
        added[0].contains("|'supervisor'|'dps_channel'|'SUPERVISOR_DPS_UNREACHABLE_AT_BOOT'|"),
        "{added:?}"
    );
}

/// The address every command uses: a TEST register is asked at the test address only — never the
/// main (possibly production) one; a PRODUCTION register is never asked at a test address — the
/// routing refuses it before anything is read or asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_register_is_asked_only_at_the_address_of_its_kind() {
    let stand = clean().await;
    let config = std::fs::read_to_string(&stand.config_path).unwrap();
    std::fs::write(
        &stand.config_path,
        config.replace(
            "endpoint = \"http://127.0.0.1:9\"",
            "endpoint = \"http://192.0.2.10:9\"\ntest_endpoint = \"http://127.0.0.1:9\"\n\
             request_timeout_seconds = 2",
        ),
    )
    .unwrap();
    let report = run_command(&stand.config_path, request(), None).await;
    assert_eq!(report.exit_code, 75, "{report:#?}");
    assert!(
        report.stdout[0].contains(" endpoint=http://127.0.0.1:9 "),
        "the test register is asked at the test address: {report:#?}"
    );

    // A production register on a gateway whose address is a test one: refused, nothing asked.
    std::fs::write(&stand.config_path, &config).unwrap();
    sqlx::query("UPDATE fiscal_number_config SET fiscal_mode = 'prod' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    let report = run_command(&stand.config_path, request(), None).await;
    assert_eq!(report.exit_code, 66, "{report:#?}");
    assert!(report.stdout.is_empty(), "{report:#?}");
    assert!(
        report.stderr[0].contains("is a PRODUCTION register"),
        "{report:#?}"
    );
}

// ───────────────────────────── the button ─────────────────────────────

/// The page offers the check (with the page's token); its first POST only says what will happen
/// — nothing is asked, nothing written; an unknown register is refused like every action.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_button_confirms_first_and_asks_nothing() {
    let stand = clean().await;
    let dps = scripted();
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    let before = snapshot(&stand.pool).await;

    let page = send(
        &router,
        get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200, "{}", page.body);
    for words in [
        "<h2>Зняття з обліку</h2>",
        &format!("action=\"/kasa/{FN}/obsluhovuvannia/check-before-deregistration\""),
        "Перевірити перед зняттям з обліку…",
        "Нічого не записується і не відправляється.",
    ] {
        assert!(page.body.contains(words), "{words}: {}", page.body);
    }

    let r = send(
        &router,
        post(
            &format!("/kasa/{FN}/obsluhovuvannia/check-before-deregistration"),
            Some(&cookie),
            &[("csrf", csrf.as_str())],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    for words in [
        "Перевірити перед зняттям з обліку: підтвердження",
        "Нічого не записується, у ДПС нічого не відправляється — лише запит.",
        "Так, виконати",
        "name=\"confirm\" value=\"1\"",
    ] {
        assert!(r.body.contains(words), "{words}: {}", r.body);
    }
    assert!(dps.calls().is_empty());
    assert_eq!(dps.status_calls(), 0);
    assert_unchanged(&before, &snapshot(&stand.pool).await);

    // An unknown register: refused as every action refuses it (exit 64), nothing asked.
    let action = ActionRequest::CheckBeforeDeregistration {
        fiscal_number: "4000000999".into(),
    }
    .parse()
    .unwrap();
    let result = service
        .runner
        .run_in_service(action, prro::operator_actions::Entry::ControlChannel)
        .await;
    assert!(
        matches!(
            result,
            Err(prro::admin::AdminError::FiscalNumberNotInConfig(_))
        ),
        "{result:?}"
    );
    assert!(dps.calls().is_empty());
    service.stop().await;
}
