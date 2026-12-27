//! The maintenance page's "Прийняти касу з ДПС" — `adopt-register` from the admin page:
//!
//! - offered only for a register that is ONLINE, its shift closed here, that never issued a
//!   document; its form, like every form of the page, carries the CSRF token;
//! - the first POST shows what will happen in plain words and changes nothing; a bad number is
//!   refused with a plain sentence;
//! - the page and the command line through the service's control channel run the SAME action:
//!   the same rows, only the actor differs (entry parity, brief §8.1 item 10);
//! - every answer and refusal reads in Ukrainian, and the journal names the new events.
//!
//! The tax service is the scripted double in the service's registry; the cashier key is the
//! repository's loadable test key (`prro_crypto/tests/fixtures/test_key40a0.pfx`).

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
use prro::operator_actions::{run_command, ActionRequest};
use prro::transports::dps::dto::{CheckAck, StatusSnapshot};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::gen::chk_income_service_server::{
    ChkIncomeService, ChkIncomeServiceServer,
};
use prro::transports::dps::gen::{
    check_response, status_response, Check, CheckRequest, CheckResponse, RroInfoResponse,
    StatusResponse,
};
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};
use serde_json::Value;

const TEST_KEY: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.pfx");
const TEST_CERT: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.cer");
const PASSWORD: &str = "password";
const TN: &str = "12345678";
const OTHER_ID: &str = "WC-1";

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
    other_z_signed_with_tn(TN)
}

/// [`other_z_signed`] with `tn` in `<DAT TN>` (the other program writes the VAT number there).
fn other_z_signed_with_tn(tn: &str) -> Vec<u8> {
    let xml = format!(
        "<RQ V='1'><DAT FN='{FN}' TN='{tn}' DI='9' ZN='41' V='1'><Z NO='41'></Z>\
         <TS>20261212200000</TS></DAT><MAC>ab</MAC></RQ>"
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

/// The tax service's two answers: `statusRro`, then `lastChk`.
fn answers(dps: &ScriptedDps, open_shift: bool, last: Result<CheckAck, DpsError>) {
    dps.push_status(Ok(StatusSnapshot {
        open_shift,
        online: true,
        last_signer: "other-program".into(),
    }));
    dps.push_last(last);
}

fn latest(data_sign: Vec<u8>) -> Result<CheckAck, DpsError> {
    Ok(CheckAck {
        id: OTHER_ID.into(),
        id_sign: vec![],
        data_sign,
    })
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

/// A register that can be adopted: ONLINE, its shift closed, no document, a cashier.
async fn adoptable() -> Stand {
    let stand = stand(true).await;
    sqlx::query("UPDATE node_state SET shift_state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    add_test_cashier(&stand);
    stand
}

fn maintenance_path() -> String {
    format!("/kasa/{FN}/obsluhovuvannia")
}

/// The actions the page offers: the `…/obsluhovuvannia/<command>` its forms post to.
fn offered(body: &str) -> Vec<String> {
    let marker = format!("action=\"{}/", maintenance_path());
    body.match_indices(&marker)
        .map(|(at, _)| {
            let rest = &body[at + marker.len()..];
            rest[..rest.find('"').unwrap()].to_string()
        })
        .collect()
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

async fn journal(router: &Router, cookie: &str) -> String {
    let r = send(router, get(&format!("/kasa/{FN}"), Some(cookie))).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    r.body
}

async fn seed(stand: &Stand) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(&stand.pool)
    .await
    .unwrap()
}

/// The page offers the adoption only to a register that is ONLINE with its shift closed and
/// never issued a document; the form carries the token and explains itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_offers_adoption_only_where_it_applies() {
    let stand = stand(false).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    let page = |router: Router, cookie: String| async move {
        let r = send(&router, get(&maintenance_path(), Some(&cookie))).await;
        assert_eq!(r.status.as_u16(), 200, "{}", r.body);
        r.body
    };

    // The shift open here: not offered (the read-only check before deregistration always is).
    let body = page(router.clone(), cookie.clone()).await;
    assert_eq!(
        offered(&body),
        vec![
            "go-offline",
            "request-offline-codes",
            "check-before-deregistration",
            "check-registration"
        ],
        "{body}"
    );

    // The shift closed, nothing issued: offered, explained, with the token.
    sqlx::query("UPDATE node_state SET shift_state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    let body = page(router.clone(), cookie.clone()).await;
    assert_eq!(
        offered(&body),
        vec![
            "go-offline",
            "request-offline-codes",
            "adopt-register",
            "check-before-deregistration",
            "check-registration"
        ],
        "{body}"
    );
    for words in [
        "<h3>Прийняти касу з ДПС</h3>",
        "Номер наступного Z-звіту (необов'язково)",
        "name=\"next_z_number\"",
        "Прийняти з ДПС…",
        "Для каси, яка вже працювала в іншій програмі або чию базу в шлюзі втрачено: служба \
         запитає в ДПС останній документ каси і продовжить від нього ланцюжок підписів — тоді \
         перше відкриття зміни пройде.",
    ] {
        assert!(body.contains(words), "{words}: {body}");
    }
    let forms = body.matches("<form").count();
    let tokens = body
        .matches(&format!(
            "<input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">"
        ))
        .count();
    assert_eq!(tokens, forms, "every form carries the token");

    // Not ONLINE: not offered.
    set_mode(&stand.pool, "OFFLINE").await;
    let body = page(router.clone(), cookie.clone()).await;
    assert!(
        !offered(&body).contains(&"adopt-register".to_string()),
        "{body}"
    );
    set_mode(&stand.pool, "ONLINE").await;

    // An issued document: not offered.
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, server_fiscal_no) \
         VALUES (?, ?, ?, 7, 'SELL', 'ACK', 'b', 't', 'ONLINE', '2026-12-01T10:00:00Z', '{}', ?, \
            'SFN-7')",
    )
    .bind(&[0x21u8; 16][..])
    .bind(&[0x22u8; 16][..])
    .bind(FN)
    .bind(&[0u8; 32][..])
    .execute(&stand.pool)
    .await
    .unwrap();
    let body = page(router.clone(), cookie.clone()).await;
    assert_eq!(
        offered(&body),
        vec![
            "go-offline",
            "request-offline-codes",
            "check-before-deregistration",
            "check-registration"
        ],
        "{body}"
    );
    service.stop().await;
}

/// The first POST says what will happen and changes nothing; a bad number is refused in words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_confirmation_says_what_will_happen_and_changes_nothing() {
    let stand = adoptable().await;
    let dps = scripted();
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;

    let r = press(&router, &cookie, &csrf, &[], false).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    for words in [
        "Прийняти касу з ДПС: підтвердження",
        "Служба запитає в ДПС стан каси та її останній документ — у ДПС нічого не \
         відправляється. Якщо документ належить цій касі, шлюз продовжить від нього ланцюжок \
         підписів, і перше відкриття зміни пройде. Якщо в ДПС відкрита зміна або незавершена \
         офлайн-сесія іншої програми, нічого не зміниться: спершу закрийте їх у тій програмі.",
        "Номер наступного Z-звіту візьметься з останнього Z-звіту в ДПС, якщо останній документ \
         — Z-звіт; інакше не зміниться.",
        "Так, виконати",
        &format!("action=\"/kasa/{FN}/obsluhovuvannia/adopt-register\""),
    ] {
        assert!(r.body.contains(words), "{words}: {}", r.body);
    }
    assert!(!r.body.contains("name=\"next_z_number\""), "{}", r.body);

    let r = press(&router, &cookie, &csrf, &[("next_z_number", " 42 ")], false).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body
            .contains("Номер наступного Z-звіту буде щонайменше 42."),
        "{}",
        r.body
    );
    assert!(
        r.body
            .contains("<input type=\"hidden\" name=\"next_z_number\" value=\"42\">"),
        "{}",
        r.body
    );

    let r = press(&router, &cookie, &csrf, &[("next_z_number", "abc")], true).await;
    assert_eq!(r.status.as_u16(), 400, "{}", r.body);
    assert!(
        r.body.contains(
            "Номер наступного Z-звіту — ціле число, не менше 1 (або залиште поле порожнім)."
        ),
        "{}",
        r.body
    );

    // Nothing asked, nothing written.
    assert!(dps.calls().is_empty());
    assert_eq!(dps.status_calls(), 0);
    assert!(rows(&stand.pool, "OPERATOR_ACTION").await.is_empty());
    assert!(rows(&stand.pool, "REGISTER_ADOPT_REFUSED").await.is_empty());
    assert_eq!(seed(&stand).await, None);
    service.stop().await;
}

/// What one entry did: the CRITICAL row (severity, actor, payload), the `OPERATOR_ACTION` rows,
/// the seed, the page's body or the command's printout.
struct Done {
    adopted: Vec<(String, Option<String>, Value)>,
    calls: Vec<(Option<String>, Value)>,
    seed: Option<Vec<u8>>,
    next_z: i64,
    page: Option<String>,
    printed: Option<prro::operator_actions::ActionReport>,
}

async fn adopt_through(page: bool, data_sign: &[u8]) -> Done {
    let stand = adoptable().await;
    let dps = scripted();
    answers(&dps, false, latest(data_sign.to_vec()));
    let service = Service::start_with_dps(&stand, !page, dps.clone()).await;
    let (page_body, printed) = if page {
        let router = service.admin_router();
        let (cookie, csrf) = sign_in(&router).await;
        let r = press(&router, &cookie, &csrf, &[], true).await;
        assert_eq!(r.status.as_u16(), 200, "{}", r.body);
        let journal = journal(&router, &cookie).await;
        (Some(format!("{}\n{journal}", r.body)), None)
    } else {
        let report = run_command(
            &stand.config_path,
            ActionRequest::AdoptRegister {
                fiscal_number: FN.into(),
                next_z_number: None,
                dry_run: false,
                resume_after_other_program: false,
            },
            None,
        )
        .await;
        (None, Some(report))
    };
    service.stop().await;
    let next_z: i64 =
        sqlx::query_scalar("SELECT next_z_report_number FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(&stand.pool)
            .await
            .unwrap();
    Done {
        adopted: rows(&stand.pool, "REGISTER_ADOPTED_FROM_TAX_SERVICE")
            .await
            .into_iter()
            .map(|(s, a, p)| (s, a, serde_json::from_str(&p).unwrap()))
            .collect(),
        calls: rows(&stand.pool, "OPERATOR_ACTION")
            .await
            .into_iter()
            .map(|(_, a, p)| (a, serde_json::from_str(&p).unwrap()))
            .collect(),
        seed: seed(&stand).await,
        next_z,
        page: page_body,
        printed,
    }
}

/// The page and the command line through the running service adopt the same way: the same
/// CRITICAL row (only the actor differs), the same seed and Z counter; the page reads it in
/// words, the command prints its line; each entry is recorded as an operator action.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_and_the_control_channel_adopt_the_same_way() {
    let data_sign = other_z_signed();
    let page = adopt_through(true, &data_sign).await;
    let channel = adopt_through(false, &data_sign).await;

    for d in [&page, &channel] {
        assert_eq!(d.adopted.len(), 1, "{:?}", d.adopted);
        assert_eq!(d.adopted[0].0, "CRITICAL");
        assert_eq!(d.next_z, 42, "the other program's Z No. 41 continues");
        assert_eq!(d.calls.len(), 1, "{:?}", d.calls);
        assert_eq!(d.calls[0].1["command"], "adopt-register");
        assert_eq!(d.calls[0].1["exit_code"], 0);
    }
    assert_eq!(page.adopted[0].2, channel.adopted[0].2, "the same row");
    assert_eq!(page.seed, channel.seed);
    assert!(page.seed.is_some());
    assert_eq!(page.adopted[0].1.as_deref(), Some("admin_ui"));
    assert_eq!(channel.adopted[0].1, None, "the command line's actor");
    assert_eq!(page.calls[0].1["via"], "admin_ui");
    assert_eq!(channel.calls[0].1["via"], "control_channel");

    let body = page.page.unwrap();
    assert!(
        body.contains(
            "Касу прийнято з ДПС: ланцюжок підписів продовжено від останнього документа в ДПС \
             (WC-1). Номер наступного Z-звіту: 42. Тепер можна відкривати зміну."
        ),
        "{body}"
    );
    assert!(
        body.contains("касу прийнято з ДПС: ланцюжок продовжено від останнього документа в ДПС"),
        "the journal names the event: {body}"
    );
    let report = channel.printed.unwrap();
    assert_eq!(report.exit_code, 0, "{report:?}");
    let seed_hex: String = channel
        .seed
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        report.stdout,
        vec![format!(
            "ADMIN_ADOPT_REGISTER OK fiscal_number={FN} dps_last_chk_id={OTHER_ID} tip=Z(NO=41) \
             adopted_seed={seed_hex} previous_seed=- witness_written=true \
             next_z_report_number=42 z_source=tip_document"
        )]
    );
}

/// Every other answer reads in plain words on the page and in the journal: refused (the tax
/// service reports a shift open; the shift open here), the tax service unreachable, nothing to
/// adopt (genesis), already in step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_answer_reads_in_plain_words() {
    let stand = adoptable().await;
    let dps = scripted();
    let data_sign = other_z_signed();
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;

    // The tax service reports a shift open.
    answers(&dps, true, latest(data_sign.clone()));
    let r = press(&router, &cookie, &csrf, &[], true).await;
    assert_eq!(r.status.as_u16(), 409, "{}", r.body);
    assert!(
        r.body.contains(
            "У ДПС відкрита зміна цієї каси. Закрийте зміну (Z-звіт) у програмі, яка її \
             відкрила, і натисніть ще раз. Нічого не змінено."
        ),
        "{}",
        r.body
    );
    assert!(
        r.body
            .contains("adopt-register refused (ADOPT_SHIFT_OPEN_ON_SERVER)"),
        "the command's own sentence: {}",
        r.body
    );
    assert!(journal(&router, &cookie)
        .await
        .contains("касу не прийнято з ДПС"));

    // The tax service cannot be reached.
    dps.push_status(Err(DpsError::Transport("connection reset".into())));
    let r = press(&router, &cookie, &csrf, &[], true).await;
    assert_eq!(r.status.as_u16(), 409, "{}", r.body);
    assert!(
        r.body
            .contains("ДПС зараз недоступна. Нічого не змінено — спробуйте пізніше."),
        "{}",
        r.body
    );

    // Nothing on the tax service yet.
    answers(&dps, false, Err(DpsError::NotFound));
    let r = press(&router, &cookie, &csrf, &[], true).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body.contains(
            "У ДПС ще немає жодного документа цієї каси — приймати нічого, каса почне ланцюжок \
             з початку."
        ),
        "{}",
        r.body
    );
    assert!(journal(&router, &cookie)
        .await
        .contains("ДПС підтвердила: документів цієї каси ще немає"));

    // Adopted, then once more: already in step.
    answers(&dps, false, latest(data_sign.clone()));
    let r = press(&router, &cookie, &csrf, &[], true).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    answers(&dps, false, latest(data_sign.clone()));
    let r = press(&router, &cookie, &csrf, &[], true).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body.contains(
            "Ланцюжок підписів уже продовжує останній документ у ДПС (WC-1) — нічого не змінено."
        ),
        "{}",
        r.body
    );
    assert!(journal(&router, &cookie)
        .await
        .contains("звірка з ДПС: ланцюжок уже продовжує останній документ"));

    // In step, with the number of the last printed Z: only the Z number is raised.
    answers(&dps, false, latest(data_sign.clone()));
    let r = press(&router, &cookie, &csrf, &[("next_z_number", "50")], true).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body.contains(
            "Ланцюжок підписів уже продовжує останній документ у ДПС (WC-1). Номер наступного \
             Z-звіту піднято з 42 до 50."
        ),
        "{}",
        r.body
    );
    assert!(journal(&router, &cookie)
        .await
        .contains("звірка з ДПС: піднято номер наступного Z-звіту"));

    // The tax service refuses to answer (the signer not registered): not "try later".
    dps.push_status(Err(DpsError::Authorization {
        code: -14,
        kind: prro::transports::dps::error::AuthorizationKind::FiscalNumberNotRegistered,
        message: "signer not registered".into(),
    }));
    let r = press(&router, &cookie, &csrf, &[], true).await;
    assert_eq!(r.status.as_u16(), 409, "{}", r.body);
    assert!(
        r.body.contains(
            "ДПС відмовила відповідати: перевірте ключ касира і те, що каса зареєстрована в ДПС \
             за цією адресою. Повторна спроба не допоможе. Нічого не змінено."
        ),
        "{}",
        r.body
    );
    assert!(!r.body.contains("спробуйте пізніше"), "{}", r.body);
    assert!(journal(&router, &cookie)
        .await
        .contains("касу не прийнято з ДПС: ДПС не відповіла"));

    // A local refusal: the shift open here.
    sqlx::query("UPDATE node_state SET shift_state = 'OPENED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    let r = press(&router, &cookie, &csrf, &[], true).await;
    assert_eq!(r.status.as_u16(), 409, "{}", r.body);
    assert!(
        r.body
            .contains("Зміна в шлюзі не закрита — спершу закрийте її."),
        "{}",
        r.body
    );
    service.stop().await;
}

/// The latest document carries the taxpayer's VAT number: adopted, and the page says to check
/// that it is the same taxpayer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_notes_a_differing_taxpayer_number() {
    let stand = adoptable().await;
    let dps = scripted();
    answers(&dps, false, latest(other_z_signed_with_tn("123456789012")));
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;

    let r = press(&router, &cookie, &csrf, &[], true).await;

    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body.contains(
            "Тепер можна відкривати зміну. Зверніть увагу: в останньому документі податковий \
             номер 123456789012, а каса налаштована з номером 12345678 — перевірте, що це той \
             самий платник."
        ),
        "{}",
        r.body
    );
    assert!(seed(&stand).await.is_some());
    service.stop().await;
}

async fn audit_rows(stand: &Stand) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(&stand.pool)
        .await
        .unwrap()
}

/// A dry run inside the service writes nothing — not even the `OPERATOR_ACTION` row every other
/// action run in the service leaves (the real run, after it, does leave one).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dry_run_in_the_service_leaves_no_row() {
    let stand = adoptable().await;
    let dps = scripted();
    answers(&dps, false, latest(other_z_signed()));
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let action = |dry_run: bool| prro::operator_actions::OperatorAction::AdoptRegister {
        fiscal_number: FN.into(),
        next_z_number: None,
        dry_run,
        resume_after_other_program: false,
    };
    let before = audit_rows(&stand).await;

    let outcome = service
        .runner
        .run_in_service(action(true), prro::operator_actions::Entry::ControlChannel)
        .await;

    assert!(
        matches!(
            outcome,
            Ok(prro::operator_actions::ActionOutcome::RegisterAdopted(
                prro::admin::AdoptRegisterOutcome::DryRun { .. }
            ))
        ),
        "{outcome:?}"
    );
    assert_eq!(audit_rows(&stand).await, before, "the dry run wrote a row");
    assert!(rows(&stand.pool, "OPERATOR_ACTION").await.is_empty());

    answers(&dps, false, latest(other_z_signed()));
    service
        .runner
        .run_in_service(action(false), prro::operator_actions::Entry::ControlChannel)
        .await
        .expect("adopted");
    assert_eq!(rows(&stand.pool, "OPERATOR_ACTION").await.len(), 1);
    service.stop().await;
}

/// Invariant #2: the runner's adoption runs under the register's write lease — while another
/// holder (a sale) has it, the action asks the tax service nothing and writes nothing; once the
/// lease is given back it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_adoption_waits_for_the_registers_write_lease() {
    let stand = adoptable().await;
    let dps = scripted();
    answers(&dps, false, latest(other_z_signed()));
    let service = Service::start_with_dps(&stand, false, dps.clone()).await;
    let held = service.app.acquire_fn_gate(FN).await;

    let runner = service.runner.clone();
    let action = tokio::spawn(async move {
        runner
            .execute(
                &prro::operator_actions::OperatorAction::AdoptRegister {
                    fiscal_number: FN.into(),
                    next_z_number: None,
                    dry_run: false,
                    resume_after_other_program: false,
                },
                None,
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    assert_eq!(
        dps.status_calls(),
        0,
        "nothing asked while the lease is held"
    );
    assert!(dps.calls().is_empty());
    assert!(!action.is_finished());
    assert_eq!(seed(&stand).await, None);

    drop(held);
    let outcome = action.await.expect("join");
    assert!(
        matches!(
            outcome,
            Ok(prro::operator_actions::ActionOutcome::RegisterAdopted(
                prro::admin::AdoptRegisterOutcome::Adopted { .. }
            ))
        ),
        "{outcome:?}"
    );
    assert_eq!(dps.status_calls(), 1);
    service.stop().await;
}

// ─── the command line with the service stopped ───

/// A tax service on a local port, for the command line with the service stopped (it opens its
/// own channel to the configured address): `statusRro` and `lastChk` answered from queues.
#[derive(Default)]
struct LocalTax {
    status: std::sync::Mutex<std::collections::VecDeque<StatusResponse>>,
    last: std::sync::Mutex<std::collections::VecDeque<CheckResponse>>,
}

#[derive(Clone)]
struct LocalTaxService(Arc<LocalTax>);

fn unscripted(what: &str) -> tonic::Status {
    tonic::Status::internal(format!("local tax service: no {what}"))
}

#[async_trait::async_trait]
impl ChkIncomeService for LocalTaxService {
    async fn send_chk_v2(
        &self,
        _request: tonic::Request<Check>,
    ) -> Result<tonic::Response<CheckResponse>, tonic::Status> {
        Err(unscripted("send"))
    }
    async fn last_chk(
        &self,
        _request: tonic::Request<CheckRequest>,
    ) -> Result<tonic::Response<CheckResponse>, tonic::Status> {
        match self.0.last.lock().unwrap().pop_front() {
            Some(r) => Ok(tonic::Response::new(r)),
            None => Err(unscripted("lastChk")),
        }
    }
    async fn ping(
        &self,
        _request: tonic::Request<Check>,
    ) -> Result<tonic::Response<CheckResponse>, tonic::Status> {
        Err(unscripted("ping"))
    }
    async fn status_rro(
        &self,
        _request: tonic::Request<CheckRequest>,
    ) -> Result<tonic::Response<StatusResponse>, tonic::Status> {
        match self.0.status.lock().unwrap().pop_front() {
            Some(r) => Ok(tonic::Response::new(r)),
            None => Err(unscripted("statusRro")),
        }
    }
    async fn info_rro(
        &self,
        _request: tonic::Request<CheckRequest>,
    ) -> Result<tonic::Response<RroInfoResponse>, tonic::Status> {
        Err(unscripted("infoRro"))
    }
}

/// Serve [`LocalTax`] on 127.0.0.1:<free port>: its state, its address, the server task.
async fn local_tax() -> (Arc<LocalTax>, String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(LocalTax::default());
    let service = LocalTaxService(state.clone());
    let task = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(ChkIncomeServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });
    (state, endpoint, task)
}

fn status_answer(open_shift: bool) -> StatusResponse {
    StatusResponse {
        open_shift,
        online: true,
        last_signer: "other-program".into(),
        status: status_response::Status::Ok as i32,
        error_message: String::new(),
    }
}

async fn node_state_rows(stand: &Stand) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(&stand.pool)
        .await
        .unwrap()
}

async fn run_alone(stand: &Stand, dry_run: bool) -> prro::operator_actions::ActionReport {
    run_command(
        &stand.config_path,
        ActionRequest::AdoptRegister {
            fiscal_number: FN.into(),
            next_z_number: None,
            dry_run,
            resume_after_other_program: false,
        },
        None,
    )
    .await
}

/// Item G + the one-step install: `prro admin adopt-register` with the service stopped, on a
/// database the service never started with (`migrate` + `add-fn` + `add-operator`: no node
/// state) — not asked (the configured address closed), refused (a shift open on the tax
/// service), the dry run, then adopted; the node state is created only by the adopting
/// transaction, and the address asked is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_with_the_service_stopped_adopts_a_fresh_database() {
    let stand = stand(false).await;
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&stand.pool)
        .await
        .unwrap();
    add_test_cashier(&stand);

    // The configured address is closed: not asked — try later.
    let report = run_alone(&stand, false).await;
    assert_eq!(report.exit_code, 75, "{report:?}");
    let text = report.stderr.join("\n");
    assert!(
        text.contains("could not be reached") && text.contains("try again later"),
        "{text}"
    );
    let not_asked = rows(&stand.pool, "REGISTER_ADOPT_NOT_ASKED").await;
    assert_eq!(not_asked.len(), 1, "{not_asked:?}");
    assert!(
        not_asked[0]
            .2
            .contains("\"endpoint\":\"http://127.0.0.1:9\""),
        "{not_asked:?}"
    );
    assert_eq!(node_state_rows(&stand).await, 0);

    // A tax service that answers. The automatic request for offline codes is on, but only the
    // running service makes it.
    let (tax, endpoint, server) = local_tax().await;
    let config = std::fs::read_to_string(&stand.config_path).unwrap();
    let (off, on) = (
        "auto_replenish_codes = false",
        "auto_replenish_codes = true",
    );
    assert!(config.contains(off));
    std::fs::write(
        &stand.config_path,
        config
            .replace("http://127.0.0.1:9", &endpoint)
            .replace(off, on),
    )
    .unwrap();
    let latest_z = || CheckResponse {
        id: OTHER_ID.into(),
        status: check_response::Status::Ok as i32,
        id_sign: Vec::new(),
        data_sign: other_z_signed(),
        error_message: String::new(),
    };

    // A shift open there: refused; no node state.
    tax.status.lock().unwrap().push_back(status_answer(true));
    tax.last.lock().unwrap().push_back(latest_z());
    let report = run_alone(&stand, false).await;
    assert_eq!(report.exit_code, 64, "{report:?}");
    assert!(
        report
            .stderr
            .join("\n")
            .contains("ADOPT_SHIFT_OPEN_ON_SERVER"),
        "{report:?}"
    );
    assert_eq!(node_state_rows(&stand).await, 0);

    // The dry run: every line, the verdict, nothing written.
    tax.status.lock().unwrap().push_back(status_answer(false));
    tax.last.lock().unwrap().push_back(latest_z());
    let report = run_alone(&stand, true).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(
        report.stdout[0],
        format!(
            "ADMIN_ADOPT_REGISTER DRY_RUN fiscal_number={FN} endpoint={endpoint} — nothing is \
             written"
        )
    );
    for line in [
        "  node state: ok — none yet",
        "  shift (tax service): ok — closed",
        &format!("  register (FN): ok — {FN} = this register's {FN}"),
        "  Z counter: ok — would become 42 (now 1, from the tip_document)",
    ] {
        assert!(
            report.stdout.iter().any(|l| l.starts_with(line)),
            "{line}: {report:#?}"
        );
    }
    assert_eq!(
        report.stdout.last().unwrap(),
        "ADMIN_ADOPT_REGISTER DRY_RUN VERDICT would adopt"
    );
    assert_eq!(
        node_state_rows(&stand).await,
        0,
        "the dry run created nothing"
    );
    assert!(rows(&stand.pool, "REGISTER_ADOPTED_FROM_TAX_SERVICE")
        .await
        .is_empty());

    // Adopted, in one step.
    tax.status.lock().unwrap().push_back(status_answer(false));
    tax.last.lock().unwrap().push_back(latest_z());
    let report = run_alone(&stand, false).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report.stdout[0].starts_with(&format!(
            "ADMIN_ADOPT_REGISTER OK fiscal_number={FN} dps_last_chk_id={OTHER_ID} tip=Z(NO=41)"
        )) && report.stdout[0].ends_with("next_z_report_number=42 z_source=tip_document"),
        "{report:?}"
    );
    assert_eq!(node_state_rows(&stand).await, 1, "created by the adoption");
    assert_eq!(rows(&stand.pool, "NODE_STATE_INITIALISED").await.len(), 1);
    let adopted = rows(&stand.pool, "REGISTER_ADOPTED_FROM_TAX_SERVICE").await;
    assert_eq!(adopted.len(), 1);
    let payload: Value = serde_json::from_str(&adopted[0].2).unwrap();
    assert_eq!(payload["endpoint"], endpoint.as_str());
    assert!(seed(&stand).await.is_some());
    use prro::services::offline_sync::auto_replenish::{
        EVENT_AFTER_TAKEN_NOT_ASKED, EVENT_ATTEMPT,
    };
    for event in [EVENT_ATTEMPT, EVENT_AFTER_TAKEN_NOT_ASKED] {
        assert!(rows(&stand.pool, event).await.is_empty(), "{event}");
    }
    server.abort();
}
