//! Re-adoption from the admin page and the words around a blocked register (rehearsal 2, F7):
//!
//! - a register the start's tip guard blocked on a mismatch reads, on the home row and the
//!   register page, «Касою працювали поза шлюзом або базу відновлено з копії: у ДПС останній
//!   документ — …, у шлюзі — ….» with «Прийняти касу заново» — or the condition that does not
//!   hold yet; the register page labels the gateway's own last document as the gateway's;
//! - «Прийняти касу заново» is the SAME action as `adopt-register --resume-after-other-program`:
//!   its button carries the consent, its confirmation shows the facts and changes nothing, the
//!   plain adoption (no consent) refuses a register with history; the command line through the
//!   service's control channel needs the flag the same way;
//! - the journal says the block in words, and «ДПС підтвердила документ» / «…офлайн-документ»
//!   by the document's origin.
//!
//! The tax service is the scripted double in the service's registry; the cashier key is the
//! repository's loadable test key. The block row is written as the tip guard writes it (the real
//! path is `tests/readopt_register.rs`). Every number here is invented.

mod admin_ui_common;
mod common;
mod operator_actions_common;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use admin_ui_common::{get, post, send, Resp};
use axum::Router;
use common::scripted_dps::ScriptedDps;
use operator_actions_common::*;
use prro::db::models::enums::Severity;
use prro::db::repositories::audit_log;
use prro::operator_actions::{run_command, ActionRequest};
use prro::transports::dps::dto::{CheckAck, StatusSnapshot};
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};
use serde_json::Value;

const TEST_KEY: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.pfx");
const TEST_CERT: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.cer");
const PASSWORD: &str = "password";
/// The other program's latest document on the tax service.
const OTHER_ID: &str = "WC-9";
/// Our newest document the tax service accepted.
const OURS: &str = "GW-LAST-1";

const TEST_CERT_DER: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/SELF_SIGNED_ENC_6929.cer"
));

struct StubRawSigner;
impl RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// The other program's last document — its Z report No. 41 — as the tax service returns it.
fn other_z_signed() -> Vec<u8> {
    let xml = format!(
        "<RQ V='1'><DAT FN='{FN}' TN='12345678' DI='9' ZN='41' V='1'><Z NO='41'></Z>\
         <TS>20261214200000</TS></DAT><MAC>ab</MAC></RQ>"
    );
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

fn scripted() -> Arc<ScriptedDps> {
    Arc::new(ScriptedDps::new(
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ))
}

/// The tax service's two answers: `statusRro`, then `lastChk` (the other program's Z).
fn answers(dps: &ScriptedDps) {
    dps.push_status(Ok(StatusSnapshot {
        open_shift: false,
        online: true,
        last_signer: "other-program".into(),
    }));
    dps.push_last(Ok(CheckAck {
        id: OTHER_ID.into(),
        id_sign: vec![],
        data_sign: other_z_signed(),
    }));
}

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

/// A document row by hand: `(id, lnd, server fiscal number, offline number)`, accepted.
async fn accepted_doc(stand: &Stand, id: u8, lnd: i64, sfn: Option<&str>, offline: Option<i64>) {
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, server_fiscal_no, offline_fiscal_no, unsigned_xml_sha256) \
         VALUES (?, ?, ?, ?, 'SELL', 'ACK', 'b', 't', ?, '2026-12-13T20:00:00Z', '{}', ?, ?, ?, ?)",
    )
    .bind(&[id; 16][..])
    .bind(&[id ^ 0xFF; 16][..])
    .bind(FN)
    .bind(lnd)
    .bind(if offline.is_some() {
        "OFFLINE"
    } else {
        "ONLINE"
    })
    .bind(&[0u8; 32][..])
    .bind(sfn)
    .bind(offline)
    .bind(&[id; 32][..])
    .execute(&stand.pool)
    .await
    .unwrap();
}

/// The rehearsal's register: it issued a document here (`GW-LAST-1`), its shift is closed, the
/// start's tip guard blocked it on a mismatch with the tax service's latest (`WC-9`); a cashier.
async fn blocked() -> Stand {
    let stand = stand(false).await;
    accepted_doc(&stand, 0x31, 99, Some(OURS), None).await;
    sqlx::query(
        "UPDATE node_state SET mode = 'BLOCKED', shift_state = 'CLOSED', \
         last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?",
    )
    .bind(&[0x31u8; 32][..])
    .bind(FN)
    .execute(&stand.pool)
    .await
    .unwrap();
    let block = serde_json::json!({
        "fiscal_number": FN,
        "divergence": "MISMATCH",
        "expected_server_fiscal_no": OURS,
        "dps_last_chk_id": OTHER_ID,
        "rationale": "boot tip-guard: our newest SUBMITTED tip's server_fiscal_no diverges",
    });
    audit_log::append(
        &stand.pool,
        "node_state",
        FN,
        "TIP_GUARD_STALE_LEDGER",
        Severity::Critical,
        None,
        Some(&block.to_string()),
    )
    .await
    .unwrap();
    // Three unused offline codes — the re-adoption drops them.
    for lnd in 1..=3i64 {
        sqlx::query(
            "INSERT INTO offline_codes (fiscal_number, code_lnd, dps_code) VALUES (?, ?, ?)",
        )
        .bind(FN)
        .bind(lnd)
        .bind(format!("P-CODE-{lnd}"))
        .execute(&stand.pool)
        .await
        .unwrap();
    }
    add_test_cashier(&stand);
    stand
}

async fn unused_codes(stand: &Stand) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL",
    )
    .bind(FN)
    .fetch_one(&stand.pool)
    .await
    .unwrap()
}

fn maintenance_path() -> String {
    format!("/kasa/{FN}/obsluhovuvannia")
}

async fn page(router: &Router, cookie: &str, path: &str) -> String {
    let r = send(router, get(path, Some(cookie))).await;
    assert_eq!(r.status.as_u16(), 200, "{path}: {}", r.body);
    r.body
}

async fn press(
    router: &Router,
    cookie: &str,
    csrf: &str,
    fields: &[(&str, &str)],
    confirm: bool,
) -> Resp {
    let mut form: Vec<(&str, &str)> = fields.to_vec();
    form.push(("csrf", csrf));
    if confirm {
        form.push(("confirm", "1"));
    }
    send(
        router,
        post(
            &format!("{}/adopt-register", maintenance_path()),
            Some(cookie),
            &form,
        ),
    )
    .await
}

const SENTENCE: &str = "Касою працювали поза шлюзом або базу відновлено з копії: у ДПС останній \
                        документ — WC-9, у шлюзі — GW-LAST-1.";

/// F7: the home row and the register page say what happened with both ids, the register page
/// labels the gateway's own last document as the gateway's, both offer «Прийняти касу заново»;
/// the maintenance page has its button (with the consent in its form). When a condition does not
/// hold, the card names it and nothing is offered. The journal says the block in words, not the
/// English rationale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_register_reads_in_words_and_offers_readoption() {
    let stand = blocked().await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;

    for path in ["/".to_string(), format!("/kasa/{FN}")] {
        let body = page(&router, &cookie, &path).await;
        for words in [
            SENTENCE,
            &format!("<a href=\"/kasa/{FN}/obsluhovuvannia#readopt\">Прийняти касу заново →</a>"),
            "<dt>Останній документ шлюза в ДПС</dt><dd class=\"mono\">GW-LAST-1</dd>",
            "<dt>Останній документ у ДПС</dt><dd class=\"mono\">WC-9</dd>",
        ] {
            // The overview is a table of one-line rows: its row says what happened with both ids
            // (in the attention badge's title, the badge a link to the register's page); the
            // labelled last documents and «Прийняти касу заново» are on the register's page.
            if path == "/" && (words.starts_with("<dt>") || words.contains("#readopt")) {
                continue;
            }
            // In that title the sentences are `; `-joined with one full stop at the very end.
            let words = match path.as_str() {
                "/" => words.strip_suffix('.').unwrap_or(words),
                _ => words,
            };
            assert!(body.contains(words), "{path}: {words}: {body}");
        }
        if path == "/" {
            assert!(
                body.contains(&format!(
                    "<a class=\"badge bad\" href=\"/kasa/{FN}\" title=\""
                )),
                "{body}"
            );
        }
        assert!(
            !body.contains("Каса заблокована: продаж неможливий."),
            "{path}: {body}"
        );
        assert!(!body.contains("Останній чек у ДПС"), "{path}: {body}");
    }

    let body = page(&router, &cookie, &maintenance_path()).await;
    for words in [
        "<h3>Прийняти касу заново</h3>",
        &format!("action=\"{}/adopt-register\"", maintenance_path()),
        "<input type=\"hidden\" name=\"resume_after_other_program\" value=\"1\">",
        "Прийняти касу заново…",
        SENTENCE,
    ] {
        assert!(body.contains(words), "{words}: {body}");
    }

    // The journal: the block in words, both ids, no English rationale.
    let journal = page(&router, &cookie, &format!("/kasa/{FN}")).await;
    assert!(
        journal.contains(
            "касу заблоковано під час запуску: документи в ДПС не збігаються з документами шлюза"
        ),
        "{journal}"
    );
    assert!(
        journal.contains("у ДПС останній документ — WC-9, у шлюзі — GW-LAST-1"),
        "{journal}"
    );
    assert!(!journal.contains("boot tip-guard"), "{journal}");

    // A condition that does not hold: named, nothing offered.
    sqlx::query("UPDATE node_state SET shift_state = 'OPENED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    let body = page(&router, &cookie, "/").await;
    assert!(
        body.contains(&format!(
            "{SENTENCE} Прийняти касу заново поки не можна. Зміна в шлюзі не закрита — спершу \
             закрийте її"
        )),
        "{body}"
    );
    assert!(!body.contains("#readopt\">"), "{body}");
    let body = page(&router, &cookie, &maintenance_path()).await;
    assert!(
        !body.contains(&format!("action=\"{}/adopt-register\"", maintenance_path())),
        "{body}"
    );
    assert!(
        body.contains("Прийняти касу заново поки не можна. Зміна в шлюзі не закрита"),
        "{body}"
    );
    // The confirmation says it too (the action itself would refuse).
    let r = press(
        &router,
        &cookie,
        &csrf,
        &[("resume_after_other_program", "1")],
        false,
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body.contains(
            "Прийняти касу заново поки не можна. Зміна в шлюзі не закрита — спершу закрийте її."
        ),
        "{}",
        r.body
    );
    service.stop().await;
}

/// «Прийняти касу заново» from the page: the first POST shows the facts and changes nothing (no
/// question to the tax service); the plain adoption (no consent) refuses a register with history
/// and asks nothing; the confirmed one adopts — the block lifted, the row with history, the
/// operator action recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readoption_from_the_page_shows_the_facts_and_needs_the_consent() {
    let stand = blocked().await;
    let dps = scripted();
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    let consent = ("resume_after_other_program", "1");

    // The confirmation: the facts, the consent carried on, nothing changed.
    let r = press(&router, &cookie, &csrf, &[consent], false).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    for words in [
        "Прийняти касу заново: підтвердження",
        "Каса вже видала через шлюз документів: 1; останній документ шлюза в ДПС — GW-LAST-1; \
         останній документ у ДПС — WC-9.",
        "Шлюз продовжить ланцюжок підписів від останнього документа в ДПС і зніме блокування; \
         історія документів у шлюзі не зміниться, локальна нумерація продовжиться.",
        "<input type=\"hidden\" name=\"resume_after_other_program\" value=\"1\">",
        "Невикористані офлайн-коди каси (3) буде вилучено — після цього запросіть нові.",
        "Так, виконати",
    ] {
        assert!(r.body.contains(words), "{words}: {}", r.body);
    }
    assert!(dps.calls().is_empty());
    assert_eq!(dps.status_calls(), 0);
    assert_eq!(mode(&stand.pool).await, "BLOCKED");
    assert!(rows(&stand.pool, "OPERATOR_ACTION").await.is_empty());

    // Without the consent (the plain adoption): refused, nothing asked.
    let r = press(&router, &cookie, &csrf, &[], true).await;
    assert_eq!(r.status.as_u16(), 409, "{}", r.body);
    assert!(
        r.body.contains(
            "Каса вже видала документи через цей шлюз (1) — прийняти її можна лише дією \
             «Прийняти касу заново» з підтвердженням."
        ),
        "{}",
        r.body
    );
    assert!(
        r.body.contains("--resume-after-other-program"),
        "the command's own sentence names the flag: {}",
        r.body
    );
    assert_eq!(dps.status_calls(), 0, "nothing asked");
    assert_eq!(mode(&stand.pool).await, "BLOCKED");
    assert_eq!(unused_codes(&stand).await, 3, "nothing dropped yet");

    // Confirmed, with the consent: adopted.
    answers(&dps);
    let r = press(&router, &cookie, &csrf, &[consent], true).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body.contains(
            "Касу прийнято заново: ланцюжок підписів продовжено від останнього документа в ДПС \
             (WC-9). Номер наступного Z-звіту: 42. Блокування знято. Історія документів у шлюзі \
             збережена. Тепер можна відкривати зміну."
        ),
        "{}",
        r.body
    );
    assert!(
        r.body.contains(
            "Невикористані офлайн-коди (3) вилучено — інша програма могла отримати ті самі: \
             запросіть нові («Запросити офлайн-коди»)."
        ),
        "{}",
        r.body
    );
    assert_eq!(unused_codes(&stand).await, 0);
    assert!(
        r.body.contains(&format!(
            "action=\"{}/request-offline-codes\"",
            maintenance_path()
        )),
        "the step that refills the pool is offered: {}",
        r.body
    );
    assert_eq!(mode(&stand.pool).await, "ONLINE");
    let adopted = rows(&stand.pool, "REGISTER_ADOPTED_FROM_TAX_SERVICE").await;
    assert_eq!(adopted.len(), 1, "{adopted:?}");
    assert_eq!(adopted[0].0, "CRITICAL");
    assert_eq!(adopted[0].1.as_deref(), Some("admin_ui"));
    let p: Value = serde_json::from_str(&adopted[0].2).unwrap();
    assert_eq!(p["with_history"], true);
    assert_eq!(p["history"]["our_last_delivered"], OURS);
    assert_eq!(p["history"]["tax_service_last"], OTHER_ID);
    assert_eq!(p["mode_before"], "BLOCKED");
    assert_eq!(p["tip_block_cleared"], true);
    let calls = rows(&stand.pool, "OPERATOR_ACTION").await;
    let last: Value = serde_json::from_str(&calls.last().unwrap().2).unwrap();
    assert_eq!(last["command"], "adopt-register");
    assert_eq!(last["exit_code"], 0);
    assert_eq!(last["via"], "admin_ui");

    // Not blocked any more: the card's sentence is gone.
    let body = page(&router, &cookie, "/").await;
    assert!(!body.contains("Касою працювали поза шлюзом"), "{body}");
    service.stop().await;
}

/// The command line through the running service's control channel — the same action: refused
/// without `--resume-after-other-program` (exit 64, the flag named), adopted with it, its NOTE
/// line saying the register has history and the block is lifted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_needs_the_flag_the_same_way() {
    let stand = blocked().await;
    let dps = scripted();
    let service = Service::start_with_dps(&stand, true, dps.clone()).await;
    let request = |consent: bool| ActionRequest::AdoptRegister {
        fiscal_number: FN.into(),
        next_z_number: None,
        dry_run: false,
        resume_after_other_program: consent,
    };

    let report = run_command(&stand.config_path, request(false), None).await;
    assert_eq!(report.exit_code, 64, "{report:?}");
    let text = report.stderr.join("\n");
    assert!(
        text.contains("ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS")
            && text.contains("--resume-after-other-program"),
        "{text}"
    );
    assert_eq!(dps.status_calls(), 0, "nothing asked");

    answers(&dps);
    let report = run_command(&stand.config_path, request(true), None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report.stdout[0].starts_with(&format!(
            "ADMIN_ADOPT_REGISTER OK fiscal_number={FN} dps_last_chk_id={OTHER_ID} tip=Z(NO=41)"
        )),
        "{report:?}"
    );
    assert_eq!(
        report.stdout[1],
        "ADMIN_ADOPT_REGISTER NOTE a register WITH history: issued 1 documents here; our last \
         delivered: GW-LAST-1; the tax service's last: WC-9; the history here is kept as it is; \
         the start's tip-check block is lifted: BLOCKED → ONLINE"
    );
    assert_eq!(mode(&stand.pool).await, "ONLINE");
    let adopted = rows(&stand.pool, "REGISTER_ADOPTED_FROM_TAX_SERVICE").await;
    assert_eq!(adopted.len(), 1);
    assert_eq!(adopted[0].1, None, "the command line's actor");
    service.stop().await;
}

/// F7: the confirmation `kvt2_confirm` writes reads «ДПС підтвердила офлайн-документ» only for a
/// document issued offline, «ДПС підтвердила документ» for an online one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_journal_says_offline_only_for_an_offline_document() {
    let stand = stand(false).await;
    accepted_doc(&stand, 0x41, 97, Some("GW-97"), None).await;
    accepted_doc(&stand, 0x42, 98, None, Some(5)).await;
    for id in [0x41u8, 0x42] {
        let entity: String = [id; 16].iter().map(|b| format!("{b:02x}")).collect();
        audit_log::append(
            &stand.pool,
            "fiscal_document",
            &entity,
            "OFFLINE_DRAIN_KVT2_ADVANCED",
            Severity::Info,
            None,
            Some(r#"{"dispatch_via":"kvt2_confirm"}"#),
        )
        .await
        .unwrap();
    }
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, _) = sign_in(&router).await;

    let journal = page(&router, &cookie, &format!("/kasa/{FN}")).await;

    assert_eq!(
        journal.matches("<td>ДПС підтвердила документ</td>").count(),
        1,
        "{journal}"
    );
    assert_eq!(
        journal
            .matches("<td>ДПС підтвердила офлайн-документ</td>")
            .count(),
        1,
        "{journal}"
    );
    service.stop().await;
}
