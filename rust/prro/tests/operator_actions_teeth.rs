//! Slice D — what the operator reads and what each entry records, pinned case by case:
//!
//! - the "Обслуговування" page: the last critical journal entry of a register in STOP / BLOCKED,
//!   the buttons of its mode, the CSRF token in EVERY form, the page of a gateway whose admin UI
//!   runs without the service (no actions), an unknown register (404), the held-documents count
//!   on the register page;
//! - every button reaches ITS action: the confirmation page names it, the confirmed POST runs it
//!   (its own answer) and records `OPERATOR_ACTION` against the register; the confirmation of a
//!   ruling names the held document and the ruling chosen; an "accepted" ruling is converged with
//!   the tax service at once, under the lease (`document_state_after`);
//! - an action for a register the database does not know takes no write lease;
//! - the control channel: a request up to the body cap is served; a usage error is recorded
//!   against its register; an answer lost on the way back (a dropped connection, `408`) is
//!   "maybe done" (exit 75), never "nothing changed" (69); an unreadable key file is named as
//!   such; the key file's writer reports what blocks it.
//!
//! Nothing reaches the tax service: the registry's channel is a lazy one to a closed local port
//! (the "accepted" ruling's question alone is answered, by one on a local port); the cashier key is
//! the repository's loadable test key (`prro_crypto/tests/fixtures/test_key40a0.pfx`, see `tests/loadable_test_key.rs`).

mod admin_ui_common;
mod operator_actions_common;

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use admin_ui_common::{get, post, send, Resp, BOUND};
use axum::Router;
use operator_actions_common::*;
use prro::db::models::enums::Severity;
use prro::db::repositories::audit_log;
use prro::operator_actions::{run_command, ActionReport, ActionRequest, Entry};
use prro::runtime::control::{self, KEY_HEADER};
use serde_json::Value;

const UNKNOWN_FN: &str = "4000000999";

fn maintenance_path() -> String {
    format!("/kasa/{FN}/obsluhovuvannia")
}

async fn maintenance(router: &Router, cookie: &str) -> Resp {
    let r = send(router, get(&maintenance_path(), Some(cookie))).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    r
}

/// A button's POST: the confirmation page, or — with `confirm` — the action.
async fn press(
    router: &Router,
    cookie: &str,
    csrf: &str,
    command: &str,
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
            &format!("{}/{command}", maintenance_path()),
            Some(cookie),
            &form,
        ),
    )
    .await
}

/// Every `<form` of the page carries the session's CSRF token.
fn assert_every_form_carries_the_token(body: &str, csrf: &str) {
    let forms = body.matches("<form").count();
    let tokens = body
        .matches(&format!(
            "<input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">"
        ))
        .count();
    assert!(forms > 0, "{body}");
    assert_eq!(tokens, forms, "every form carries the token:\n{body}");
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

/// `(entity_id, payload)` of every `OPERATOR_ACTION` row, oldest first.
async fn operator_actions(pool: &sqlx::SqlitePool) -> Vec<(String, Value)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT entity_id, coalesce(event_payload_json, '{}') FROM audit_log \
         WHERE event_type = 'OPERATOR_ACTION' ORDER BY audit_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(e, p)| (e, serde_json::from_str(&p).unwrap()))
        .collect()
}

// ───────────────────────────── the page ─────────────────────────────

/// A register in STOP: the page names its newest CRITICAL journal entry (not another
/// register's, not a non-critical one), or says none was found; it offers "Зняти стоп" and
/// nothing else; every form carries the token; no "actions unavailable" banner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_register_shows_its_last_critical_entry_and_the_reset() {
    let stand = stand(false).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;

    let page = maintenance(&router, &cookie).await;
    assert!(
        page.body.contains("Причину в журналі не знайдено."),
        "{}",
        page.body
    );

    for (entity, event, severity) in [
        (FN, "STAGE_SEND_REJECTED", Severity::Critical),
        ("4000000099", "TEST_WRAPPER_BUG", Severity::Critical),
        (FN, "STAGE_SEND_RESULT", Severity::Info),
    ] {
        audit_log::append(&stand.pool, "fn", entity, event, severity, None, None)
            .await
            .unwrap();
    }
    let page = maintenance(&router, &cookie).await;
    assert!(
        page.body.contains(
            "<p>Остання важлива подія: ДПС відхилила документ \
             <span class=\"small mono\">STAGE_SEND_REJECTED</span>, "
        ),
        "{}",
        page.body
    );
    assert!(
        !page.body.contains("Причину в журналі не знайдено."),
        "{}",
        page.body
    );
    assert!(!page.body.contains("Дії недоступні"), "{}", page.body);
    assert_eq!(
        offered(&page.body),
        vec![
            "reset-stop-mode",
            "check-before-deregistration",
            "check-registration"
        ],
        "{}",
        page.body
    );
    assert_every_form_carries_the_token(&page.body, &csrf);
    service.stop().await;
}

/// Each mode offers its own buttons, every form with the token; a held document brings its
/// ruling forms (and, for a lost answer, "check in the tax service" and — an online sale — "send
/// once more").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_mode_offers_its_buttons_and_every_form_carries_the_token() {
    let stand = stand(false).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    // The read-only check before deregistration and the registration check are offered in every
    // mode, last.
    for (mode_now, want) in [
        (
            "ONLINE",
            vec![
                "go-offline",
                "request-offline-codes",
                "check-before-deregistration",
                "check-registration",
            ],
        ),
        (
            "OFFLINE",
            vec![
                "go-online",
                "check-before-deregistration",
                "check-registration",
            ],
        ),
        (
            "BLOCKED",
            vec![
                "recheck-tip",
                "check-before-deregistration",
                "check-registration",
            ],
        ),
    ] {
        set_mode(&stand.pool, mode_now).await;
        let page = maintenance(&router, &cookie).await;
        assert_eq!(offered(&page.body), want, "{mode_now}: {}", page.body);
        assert_every_form_carries_the_token(&page.body, &csrf);
        assert!(
            !page.body.contains(NOTHING_TO_DO),
            "{mode_now} has actions, so the page must not say there are none"
        );
    }
    // A mode with no button of its own and no held document: the page says so in words (only
    // the two checks of the registration are offered).
    set_mode(&stand.pool, "GOING_ONLINE").await;
    let page = maintenance(&router, &cookie).await;
    assert_eq!(
        offered(&page.body),
        vec!["check-before-deregistration", "check-registration"],
        "{}",
        page.body
    );
    assert!(page.body.contains(NOTHING_TO_DO), "{}", page.body);
    seed_pending(&stand.pool).await;
    let page = maintenance(&router, &cookie).await;
    assert_eq!(
        offered(&page.body),
        vec![
            "check-held",
            "resolve-operator-pending",
            "resolve-operator-pending",
            "retry-delivery",
            "check-before-deregistration",
            "check-registration"
        ],
        "{}",
        page.body
    );
    assert!(
        page.body
            .contains("відповідь ДПС загубилася — невідомо, чи ДПС прийняла документ"),
        "{}",
        page.body
    );
    assert_every_form_carries_the_token(&page.body, &csrf);
    assert!(
        !page.body.contains(NOTHING_TO_DO),
        "held documents have actions, so the page must not say there are none"
    );
    service.stop().await;
}

/// What the maintenance page says when a register needs nothing.
const NOTHING_TO_DO: &str = "Зараз для цієї каси дій немає.";

/// The admin UI without the service (no action runner): the page says the actions are
/// unavailable and offers none; a POST changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_service_the_page_offers_no_actions() {
    let stand = stand(false).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, false).await;
    let state = prro::admin_ui::AdminUiState::with_clock(
        service.app.db().clone(),
        service.app.db_secure().clone(),
        None,
        BOUND.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    );
    let router = prro::admin_ui::router(state);
    let (cookie, csrf) = sign_in(&router).await;
    let page = maintenance(&router, &cookie).await;
    assert!(
        page.body
            .contains("Дії недоступні: адмінку запущено без служби."),
        "{}",
        page.body
    );
    assert!(offered(&page.body).is_empty(), "{}", page.body);
    let r = press(
        &router,
        &cookie,
        &csrf,
        "reset-stop-mode",
        &[("reason", "fixed")],
        true,
    )
    .await;
    assert!(r.body.contains("Дії недоступні"), "{}", r.body);
    assert_eq!(mode(&stand.pool).await, "STOP_MODE");
    assert!(operator_actions(&stand.pool).await.is_empty());
    service.stop().await;
}

/// A register the gateway does not have: 404 and a page that says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_register_is_not_found() {
    let stand = stand(false).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, _) = sign_in(&router).await;
    let r = send(
        &router,
        get(
            &format!("/kasa/{UNKNOWN_FN}/obsluhovuvannia"),
            Some(&cookie),
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 404, "{}", r.body);
    assert!(
        r.body
            .contains(&format!("Каси {UNKNOWN_FN} у шлюзі немає.")),
        "{}",
        r.body
    );
    service.stop().await;
}

/// The register page counts the held documents — only when there are some.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_register_page_counts_held_documents() {
    let stand = stand(false).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, _) = sign_in(&router).await;
    let r = send(&router, get(&format!("/kasa/{FN}"), Some(&cookie))).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(r.body.contains("Обслуговування каси"), "{}", r.body);
    assert!(!r.body.contains("утримано документів"), "{}", r.body);
    seed_pending(&stand.pool).await;
    let r = send(&router, get(&format!("/kasa/{FN}"), Some(&cookie))).await;
    assert!(r.body.contains("утримано документів: 1"), "{}", r.body);
    service.stop().await;
}

/// The confirmation of a ruling names the held document and what the ruling will do; an
/// "accepted" ruling without the tax service's number is refused with a plain sentence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_confirmation_of_a_ruling_names_the_document_and_the_ruling() {
    let stand = stand(false).await;
    seed_pending(&stand.pool).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    let ruling = |resolution: &'static str, number: Option<&'static str>| {
        let mut f = vec![("reservation_id", RES_HEX), ("resolution", resolution)];
        if let Some(n) = number {
            f.push(("accepted_fiscal_number", n));
        }
        f
    };
    let held = format!("№ {HELD_LND} — продаж, 150,00");

    let r = press(
        &router,
        &cookie,
        &csrf,
        "resolve-operator-pending",
        &ruling("accepted", Some("123456")),
        false,
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(r.body.contains(&format!("Документ {held}")), "{}", r.body);
    assert!(
        r.body
            .contains("буде записано як ПРИЙНЯТИЙ ДПС з фіскальним номером «123456»"),
        "{}",
        r.body
    );
    assert!(
        r.body
            .contains("name=\"accepted_fiscal_number\" value=\"123456\""),
        "{}",
        r.body
    );
    assert_every_form_carries_the_token(&r.body, &csrf);

    let r = press(
        &router,
        &cookie,
        &csrf,
        "resolve-operator-pending",
        &ruling("not-accepted-offline", None),
        false,
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body.contains(&format!("Офлайн-документ {held}")),
        "{}",
        r.body
    );
    assert!(
        r.body
            .contains("всі наступні офлайн-документи цієї офлайн-сесії — скасовано"),
        "{}",
        r.body
    );

    let r = press(
        &router,
        &cookie,
        &csrf,
        "resolve-operator-pending",
        &ruling("accepted", None),
        false,
    )
    .await;
    assert_eq!(r.status.as_u16(), 400, "{}", r.body);
    assert!(
        r.body
            .contains("Вкажіть фіскальний номер, під яким ДПС прийняла документ."),
        "{}",
        r.body
    );
    assert_eq!(doc_state(&stand.pool).await, "SENDING", "nothing changed");
    assert!(operator_actions(&stand.pool).await.is_empty());
    service.stop().await;
}

/// The three buttons that ask the tax service reach THEIR action: the confirmation page names
/// it, the confirmed POST runs it (each answers in its own way) and records `OPERATOR_ACTION`
/// against the register.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_button_that_asks_the_tax_service_reaches_its_action() {
    let stand = stand(false).await;
    add_test_cashier(&stand);
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    for (command, title, answer, status) in [
        (
            "recheck-tip",
            "Перевірити блокування: підтвердження",
            "Каса не заблокована (зараз: онлайн).",
            409,
        ),
        (
            "check-held",
            "Перевірити утриманий документ: підтвердження",
            "Утриманих документів, які можна перевірити, немає — у ДПС нічого не питали.",
            200,
        ),
        (
            "request-offline-codes",
            "Запросити офлайн-коди: підтвердження",
            "Отримати коди не вдалося — спробуйте пізніше.",
            409,
        ),
    ] {
        let r = press(&router, &cookie, &csrf, command, &[], false).await;
        assert_eq!(r.status.as_u16(), 200, "{command}: {}", r.body);
        assert!(r.body.contains(title), "{command}: {}", r.body);
        assert!(
            r.body
                .contains(&format!("action=\"/kasa/{FN}/obsluhovuvannia/{command}\"")),
            "{command}: {}",
            r.body
        );
        let r = press(&router, &cookie, &csrf, command, &[], true).await;
        assert_eq!(r.status.as_u16(), status, "{command}: {}", r.body);
        assert!(r.body.contains(answer), "{command}: {}", r.body);
    }
    let calls = operator_actions(&stand.pool).await;
    let commands: Vec<&str> = calls
        .iter()
        .map(|(_, p)| p["command"].as_str().unwrap())
        .collect();
    assert_eq!(
        commands,
        vec!["recheck-tip", "check-held", "request-offline-codes"]
    );
    for (entity, payload) in &calls {
        assert_eq!(entity, FN, "{payload}");
        assert_eq!(payload["fiscal_number"], FN, "{payload}");
        assert_eq!(payload["via"], "admin_ui", "{payload}");
    }
    assert_eq!(mode(&stand.pool).await, "ONLINE");
    service.stop().await;
}

/// An attached CMS around `content` over the committed test certificate, its signature a stub.
fn attached_cms(content: &[u8]) -> Vec<u8> {
    use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};
    struct Stub;
    impl RawSigner for Stub {
        fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, SignerError> {
            Ok(vec![0u8; 64])
        }
    }
    let options = CmsBuildOptions {
        attached: true,
        signing_time: Some(std::time::SystemTime::now()),
    };
    CmsSigner {
        cert_der: include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer"),
        signer: &Stub,
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
    .sign_with(content, options)
    .expect("an attached CMS")
    .cms_der
}

/// An "accepted" ruling is converged with the tax service at once, under the lease: the report
/// carries the document's state afterwards (here `SENT` — the tax service answers the ruling's
/// question with that number and the held document's content, and the next one with an error
/// status), and the page does not say the confirmation is left to the service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_ruling_is_converged_at_once() {
    const HELD: &[u8] = b"<CHECK>the held document</CHECK>";
    let mut stand = stand(false).await;
    add_test_cashier(&stand);
    stand
        .answered_by(vec![latest_check("123456", &attached_cms(HELD))])
        .await;
    seed_pending(&stand.pool).await;
    sqlx::query("UPDATE fiscal_documents SET unsigned_xml_sha256 = ? WHERE lnd = ?")
        .bind(<sha2::Sha256 as sha2::Digest>::digest(HELD).to_vec())
        .bind(HELD_LND)
        .execute(&stand.pool)
        .await
        .unwrap();
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    let r = press(
        &router,
        &cookie,
        &csrf,
        "resolve-operator-pending",
        &[
            ("reservation_id", RES_HEX),
            ("resolution", "accepted"),
            ("accepted_fiscal_number", "123456"),
        ],
        true,
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(
        r.body.contains("Фіскальний номер документа: 123456."),
        "{}",
        r.body
    );
    assert!(
        // The command line's line, as the page shows it (`=` escaped).
        r.body.contains("document_state_after&#61;SENT"),
        "the convergence ran: {}",
        r.body
    );
    assert!(
        !r.body
            .contains("Підтвердити документ у ДПС зараз не вдалося"),
        "{}",
        r.body
    );
    assert_eq!(doc_state(&stand.pool).await, "SENT");
    let calls = operator_actions(&stand.pool).await;
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].0, FN);
    assert_eq!(calls[0].1["fiscal_number"], FN);
    service.stop().await;
}

/// An action for a register the database does not know takes no write lease (the lease map is
/// never pruned): it is refused at once even while that name's lease is held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_action_for_an_unknown_register_takes_no_lease() {
    let stand = stand(false).await;
    let service = Service::start(&stand, false).await;
    let _held = service.app.acquire_fn_gate(UNKNOWN_FN).await;
    let action = ActionRequest::ResetStopMode {
        fiscal_number: UNKNOWN_FN.into(),
        reason: "fixed".into(),
    }
    .parse()
    .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        service.runner.run_in_service(action, Entry::AdminPage),
    )
    .await
    .expect("refused at once, without waiting for a lease");
    assert!(result.is_err(), "{result:?}");
    service.stop().await;
}

// ───────────────────────────── the control channel ─────────────────────────────

/// POST `body` to the running channel with its key: (status, body).
async fn channel_post(addr: SocketAddr, key: String, body: String) -> (u16, String) {
    let url = format!("http://{addr}{}", control::ACTION_PATH);
    tokio::task::spawn_blocking(move || {
        match ureq::post(&url)
            .set("Content-Type", "application/json")
            .set(KEY_HEADER, &key)
            .send_string(&body)
        {
            Ok(r) => (r.status(), r.into_string().unwrap()),
            Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
            Err(e) => panic!("transport: {e}"),
        }
    })
    .await
    .unwrap()
}

/// A request well under the body cap (8 KiB; here 4 KiB of reason) is served, not refused as
/// too large. (Over the cap: `413`, `tests/control_channel.rs`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_under_the_body_cap_is_served() {
    let stand = stand(true).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, true).await;
    let ch = service.channel.as_ref().unwrap();
    let body = serde_json::to_string(&ActionRequest::ResetStopMode {
        fiscal_number: FN.into(),
        reason: "r".repeat(4096),
    })
    .unwrap();
    assert!(body.len() > 4096, "{}", body.len());
    let (status, text) = channel_post(ch.addr, ch.key.clone(), body).await;
    assert_eq!(status, 200, "{text}");
    let report: ActionReport = serde_json::from_str(&text).unwrap();
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(mode(&stand.pool).await, "ONLINE");
    service.stop().await;
}

/// A request the service cannot parse is answered with the usage error (exit 64) and recorded
/// against ITS register.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_usage_error_through_the_channel_is_recorded_against_its_register() {
    let stand = stand(true).await;
    seed_pending(&stand.pool).await;
    let service = Service::start(&stand, true).await;
    let ch = service.channel.as_ref().unwrap();
    let body = serde_json::to_string(&ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: "zz".into(),
        resolution: "not-accepted".into(),
        accepted_fiscal_number: None,
        mac_seed: None,
    })
    .unwrap();
    let (status, text) = channel_post(ch.addr, ch.key.clone(), body).await;
    assert_eq!(status, 200, "{text}");
    let report: ActionReport = serde_json::from_str(&text).unwrap();
    assert_eq!(report.exit_code, 64, "{report:?}");
    let calls = operator_actions(&stand.pool).await;
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].0, FN);
    assert_eq!(calls[0].1["fiscal_number"], FN);
    assert_eq!(calls[0].1["command"], "resolve-operator-pending");
    assert_eq!(calls[0].1["exit_code"], 64);
    assert_eq!(doc_state(&stand.pool).await, "SENDING");
    service.stop().await;
}

/// A local server that reads one whole HTTP request, then answers `answer` (or nothing) and
/// closes the connection. Returns its address and the request it read.
fn one_request_server(
    answer: Option<&'static str>,
) -> (SocketAddr, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
            if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0);
                if got.len() >= end + 4 + len {
                    break;
                }
            }
        }
        if let Some(a) = answer {
            stream.write_all(a.as_bytes()).unwrap();
        }
        String::from_utf8_lossy(&got).into_owned()
    });
    (addr, handle)
}

/// The service runs (its mark held) and its key file names `addr`.
fn point_the_key_file_at(stand: &Stand, addr: SocketAddr) {
    std::fs::write(
        control::key_file_path(&stand.cfg.database.db_path),
        format!(
            r#"{{"listen":"{addr}","key":"{}","pid":1}}"#,
            "ab".repeat(32)
        ),
    )
    .unwrap();
}

/// The request reached the service but its answer did not come back — the connection dropped,
/// or the request's time ran out (`408`): the action may have been done. Exit 75 ("look it up
/// before running it again"), never 69 ("nothing was changed").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_lost_on_the_way_back_may_have_been_done() {
    let stand = stand(false).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, false).await;
    let request = ActionRequest::ResetStopMode {
        fiscal_number: FN.into(),
        reason: "fixed".into(),
    };
    for answer in [
        None,
        Some("HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
    ] {
        let (addr, server) = one_request_server(answer);
        point_the_key_file_at(&stand, addr);
        let report = run_command(&stand.config_path, request.clone(), None).await;
        let seen = server.join().unwrap();
        assert!(
            seen.starts_with(&format!("POST {} ", control::ACTION_PATH)),
            "{seen}"
        );
        assert_eq!(report.exit_code, 75, "{answer:?}: {report:?}");
        assert!(
            report.stderr[0].contains("The service may have done it"),
            "{report:?}"
        );
    }
    assert_eq!(mode(&stand.pool).await, "STOP_MODE");
    service.stop().await;
}

/// A key file that exists but cannot be read is reported as such — not as "no key file".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_key_file_is_named_as_such() {
    let stand = stand(false).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, false).await;
    std::fs::create_dir(control::key_file_path(&stand.cfg.database.db_path)).unwrap();
    let report = run_command(
        &stand.config_path,
        ActionRequest::ResetStopMode {
            fiscal_number: FN.into(),
            reason: "fixed".into(),
        },
        None,
    )
    .await;
    assert_eq!(report.exit_code, 69, "{report:?}");
    assert!(report.stderr[0].contains("could not be read"), "{report:?}");
    assert!(!report.stderr[0].contains("no key file"), "{report:?}");
    assert_eq!(mode(&stand.pool).await, "STOP_MODE");
    service.stop().await;
}

/// The key file's writer reports what blocks it: a leftover temporary path it cannot remove
/// (here a directory) is that error, not a later one.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_key_file_writer_reports_what_blocks_it() {
    let stand = stand(true).await;
    let db = &stand.cfg.database.db_path;
    let mut tmp = control::key_file_path(db).into_os_string();
    tmp.push(".tmp");
    std::fs::create_dir(&tmp).unwrap();
    let err = control::publish_key(db, "127.0.0.1:1".parse().unwrap()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::IsADirectory, "{err}");
    assert!(!control::key_file_path(db).exists());
}
