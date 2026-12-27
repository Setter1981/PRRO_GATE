//! Admin page, slice C — what the operator is told and what the page lets through, pinned
//! at the HTTP level: the cashier form's choice between an uploaded key and a key path (a
//! browser sends an empty file part when no file is chosen), a blank password, the
//! registration's own refusals in words, the cashier form's body limit (the largest key
//! file must reach the form), the "Шлюз" page (which register is not in the gateway yet,
//! where each register sends its documents and why a setting would stop the service, the
//! yes / no of the offline automation), and the settings pages without settings or for an
//! unknown register, and a tax rate as it is shown for editing. Mutation-gate teeth for
//! admin slice C (#468).

mod admin_ui_common;
mod admin_ui_write_common;

use std::sync::Arc;

use admin_ui_common::{get, login, post, send, ui, visible_text, Resp, BOUND};
use admin_ui_write_common::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use prro::admin_ui::{self, AdminSettings, AdminUiState, MAX_UPLOAD_BODY_BYTES};
use prro::admin_w4_z0::{self as cfg, AddFnArgs, AddTaxGroupArgs};
use prro::config::AppConfig;
use prro::db::{open_pool, open_secure_pool};
use prro::services::time_budget::SystemClock;
use sqlx::SqlitePool;

const PASSWORD: &str = "Kv1t-Pass-90417";
const INN: &str = "3456789012";
const NAME: &str = "Ірина Касирка";
const UNKNOWN_FN: &str = "9999999999";

/// What a person reads on the page: the visible text, whitespace collapsed, the one entity
/// our texts carry (an apostrophe) decoded.
fn seen(html: &str) -> String {
    visible_text(html)
        .replace("&#39;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

async fn add_register(main: &SqlitePool, secure: &SqlitePool, fiscal_number: &str, mode: &str) {
    let new = AddFnArgs {
        fiscal_number: fiscal_number.into(),
        tax_number: "12345678".into(),
        fiscal_mode: mode.into(),
        vat_payer_inn: None,
        org_name: None,
        point_name: None,
        org_address: None,
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    }
    .into_new_fn_config()
    .unwrap();
    cfg::add_fn(main, secure, &new).await.unwrap();
}

async fn operators(secure: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT operator_id, fiscal_number FROM operators ORDER BY rowid")
        .fetch_all(secure)
        .await
        .unwrap()
}

/// A cashier form POST with these fields and, optionally, one file part.
async fn cashier_post(
    ui: &WUi,
    fiscal_number: &str,
    cookie: &str,
    fields: &[(&str, &str)],
    file: Option<(&str, &str, &[u8])>,
) -> Resp {
    send(
        &ui.router,
        multipart(
            &format!("/kasa/{fiscal_number}/kasyr"),
            Some(cookie),
            fields,
            file,
        ),
    )
    .await
}

/// The cashier's key written to a path on this computer.
fn key_on_disk(ui: &WUi) -> String {
    let path = ui.dir.path().join("elsewhere.jks");
    std::fs::write(&path, cashier_jks(PASSWORD)).unwrap();
    path.display().to_string()
}

// ───────────────────────────── "Додати касира" ─────────────────────────────

/// A browser sends the file field even when no file is chosen — `filename=""`, no bytes.
/// That is NOT an upload: a cashier named by key path is registered.
#[tokio::test]
async fn a_key_path_with_the_browsers_empty_file_part_registers_the_cashier() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    let key_path = key_on_disk(&ui);
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = cashier_post(
        &ui,
        FN_A,
        &cookie,
        &[
            ("csrf", &csrf),
            ("name", NAME),
            ("inn", INN),
            ("key_path", &key_path),
            ("password", PASSWORD),
        ],
        Some(("key_file", "", b"")),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", seen(&r.body));
    assert!(seen(&r.body).contains("Касира додано"), "{}", seen(&r.body));
    assert_eq!(operators(&ui.secure).await, vec![(INN.into(), FN_A.into())]);
    assert!(files_under(&ui.keys_dir).is_empty(), "nothing uploaded");
}

/// A chosen file that is empty IS an upload — refused as not a key, not mistaken for
/// "no file chosen".
#[tokio::test]
async fn an_empty_chosen_file_is_refused_as_not_a_key() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = cashier_post(
        &ui,
        FN_A,
        &cookie,
        &[
            ("csrf", &csrf),
            ("name", NAME),
            ("inn", INN),
            ("password", PASSWORD),
        ],
        Some(("key_file", "empty.jks", b"")),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", seen(&r.body));
    let text = seen(&r.body);
    assert!(
        text.contains("Файл не схожий на ключ, який шлюз уміє відкрити"),
        "{text}"
    );
    assert!(!text.contains("Оберіть файл ключа"), "{text}");
    assert!(operators(&ui.secure).await.is_empty());
    assert!(files_under(&ui.keys_dir).is_empty());
}

/// A password of spaces is no password: refused before the key is even opened (not
/// reported as a wrong password).
#[tokio::test]
async fn a_password_of_spaces_is_refused_as_missing() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    let key_path = key_on_disk(&ui);
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = cashier_post(
        &ui,
        FN_A,
        &cookie,
        &[
            ("csrf", &csrf),
            ("name", NAME),
            ("inn", INN),
            ("key_path", &key_path),
            ("password", "   "),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", seen(&r.body));
    let text = seen(&r.body);
    assert!(text.contains("Вкажіть пароль до ключа."), "{text}");
    assert!(!text.contains("Невірний пароль"), "{text}");
    assert!(operators(&ui.secure).await.is_empty());
}

/// The registration's own refusals reach the operator in words: an empty name, a cashier
/// already on the register, a register the gateway does not have.
#[tokio::test]
async fn the_registrations_refusals_are_told_in_words() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    let key_path = key_on_disk(&ui);
    let (cookie, csrf) = sign_in(&ui.router).await;
    let form = |name: &'static str| -> Vec<(&'static str, String)> {
        vec![
            ("csrf", csrf.clone()),
            ("name", name.to_string()),
            ("inn", INN.to_string()),
            ("key_path", key_path.clone()),
            ("password", PASSWORD.to_string()),
        ]
    };
    fn as_refs<'a>(f: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
        f.iter().map(|(k, v)| (*k, v.as_str())).collect()
    }

    // An empty name: the key opens, the registration refuses.
    let no_name = form("");
    let r = cashier_post(&ui, FN_A, &cookie, &as_refs(&no_name), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", seen(&r.body));
    let text = seen(&r.body);
    assert!(
        text.contains("Поле «Ім'я касира» не може бути порожнім."),
        "{text}"
    );

    // The cashier registered once; the same cashier again is refused.
    let ok = form(NAME);
    let r = cashier_post(&ui, FN_A, &cookie, &as_refs(&ok), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", seen(&r.body));
    let r = cashier_post(&ui, FN_A, &cookie, &as_refs(&ok), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", seen(&r.body));
    let text = seen(&r.body);
    assert!(
        text.contains("Цей касир (ІПН) уже зареєстрований на цій касі."),
        "{text}"
    );

    // A register the gateway does not have.
    let r = cashier_post(&ui, UNKNOWN_FN, &cookie, &as_refs(&ok), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", seen(&r.body));
    let text = seen(&r.body);
    assert!(
        text.contains(&format!("Каси {UNKNOWN_FN} у шлюзі немає.")),
        "{text}"
    );
    assert_eq!(operators(&ui.secure).await, vec![(INN.into(), FN_A.into())]);
}

async fn body_len(req: Request<Body>) -> usize {
    axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap()
        .len()
}

/// The largest key file the cashier form takes, as the form tells the operator: 64 KiB —
/// written out here, not taken from the constant, so a changed limit is seen.
const KEY_LIMIT: usize = 64 * 1024;

/// A key file of up to 64 KiB is taken (one byte more is refused as too large, in words);
/// the form's body may be up to [`MAX_UPLOAD_BODY_BYTES`] — twice the largest key file, so
/// that file and the other fields always reach the form; one byte more is refused before
/// the form is read.
#[tokio::test]
async fn the_cashier_form_takes_a_64_kib_key_file_and_its_body_limit_is_exact() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let form = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/kasyr"), Some(&cookie)),
    )
    .await;
    assert!(
        seen(&form.body).contains("до 64 КіБ"),
        "{}",
        seen(&form.body)
    );
    let fields = [
        ("csrf", csrf.as_str()),
        ("name", NAME),
        ("inn", INN),
        ("password", PASSWORD),
    ];
    let path = format!("/kasa/{FN_A}/kasyr");
    let with_file = |n: usize| {
        multipart(
            &path,
            Some(&cookie),
            &fields,
            Some(("key_file", "big.jks", &vec![b'k'; n])),
        )
    };

    // A file of the largest accepted size (not a key) reaches the form, passes the size
    // check and is looked at; one byte more is too large.
    let r = send(&ui.router, with_file(KEY_LIMIT)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", seen(&r.body));
    assert!(
        seen(&r.body).contains("не схожий на ключ"),
        "{}",
        seen(&r.body)
    );
    let r = send(&ui.router, with_file(KEY_LIMIT + 1)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", seen(&r.body));
    assert!(
        seen(&r.body).contains("Файл ключа завеликий"),
        "{}",
        seen(&r.body)
    );

    // The whole body at exactly the limit is read by the form (which refuses the file as
    // too large, in words); one byte more is refused before the form.
    assert_eq!(MAX_UPLOAD_BODY_BYTES, 2 * KEY_LIMIT);
    let overhead = body_len(with_file(0)).await;
    let at_limit = MAX_UPLOAD_BODY_BYTES - overhead;
    assert_eq!(body_len(with_file(at_limit)).await, MAX_UPLOAD_BODY_BYTES);
    let r = send(&ui.router, with_file(at_limit)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", seen(&r.body));
    assert!(
        seen(&r.body).contains("Файл ключа завеликий"),
        "{}",
        seen(&r.body)
    );
    let r = send(&ui.router, with_file(at_limit + 1)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(files_under(&ui.keys_dir).is_empty());
}

// ───────────────────────────── "Шлюз" ─────────────────────────────

/// The page with settings over the harness config whose `[supervisor.dps]` block is `dps`.
struct Gw {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    secure: SqlitePool,
    router: axum::Router,
}

async fn gateway_with_dps(dps: &str) -> Gw {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = config_toml(dir.path());
    let start = base.find("[supervisor.dps]").unwrap();
    let end = base[start..].find("[offline]").unwrap() + start;
    let toml = format!("{}{dps}\n\n{}", &base[..start], &base[end..]);
    let cfg = AppConfig::from_toml(&toml).expect("config");
    let main = open_pool(&cfg.database.db_path).await.expect("main");
    let secure = open_secure_pool(&cfg.database.secure_db_path)
        .await
        .expect("secure");
    let settings = AdminSettings {
        keys_dir: admin_ui::keys_dir_for(&cfg),
        config: cfg,
        loader: Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        provider: Arc::new(NoNetwork),
    };
    let state = AdminUiState::with_clock(
        main.clone(),
        secure.clone(),
        None,
        BOUND.parse().unwrap(),
        Arc::new(SystemClock),
        10,
    )
    .with_settings(settings);
    Gw {
        _dir: dir,
        main,
        secure,
        router: admin_ui::router(state),
    }
}

/// A listener whose register is not in the gateway yet is marked so; once the register
/// is added the mark goes. Each register's row says where its documents go — a test
/// register to the address for test registers, a production one to the main address
/// (without the credentials written into it). The offline automation is yes / no.
#[tokio::test]
async fn the_gateway_page_says_which_register_is_missing_and_where_each_one_sends() {
    let ui = wui().await;
    let (cookie, _) = sign_in(&ui.router).await;
    const MISSING: &str = "каси ще немає в шлюзі";

    // Only the register WITHOUT a listener exists: the listener's register is missing.
    add_register(&ui.main, &ui.secure, FN_B, "prod").await;
    let r = send(&ui.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r.body);
    assert!(
        text.contains(&format!("{FN_A} {MISSING}")),
        "the listener's register is not in the gateway: {text}"
    );

    // The listener's register added: no mark any more.
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    let r = send(&ui.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r.body);
    assert!(!text.contains(MISSING), "{text}");

    // The addresses, each next to its label, and each register's route.
    for shown in [
        "Основна адреса https://dps.example.invalid:9443",
        "Адреса для тестових кас https://cabinet.tax.gov.ua:9443",
        &format!("{FN_A} тестова https://cabinet.tax.gov.ua:9443"),
        &format!("{FN_B} фіскальна https://dps.example.invalid:9443"),
    ] {
        assert!(text.contains(shown), "{shown:?} not shown: {text}");
    }
    assert!(!r.body.contains(ADDRESS_SECRET));

    // Yes / no, as configured (`auto_replenish_codes = true`, `auto_enter_on_unreachable = false`).
    for shown in [
        "Сам просити офлайн-коди так",
        "Сам переходити в офлайн, коли ДПС недоступна ні",
    ] {
        assert!(text.contains(shown), "{shown:?} not shown: {text}");
    }
}

/// An address that would stop the service is named as such, in words of the page's own,
/// on the row of each register it concerns.
#[tokio::test]
async fn the_gateway_page_says_why_an_address_would_stop_the_service() {
    // The address for test registers is not a test one.
    let ui = gateway_with_dps(
        "[supervisor.dps]\nendpoint = \"https://dps.example.invalid:9443\"\n\
         test_endpoint = \"https://other.example.invalid:9443\"",
    )
    .await;
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    let (cookie, _) = sign_in(&ui.router).await;
    let r = send(&ui.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r.body);
    let why = "адреса для тестових кас не тестова — служба з такими налаштуваннями не запуститься";
    assert!(
        text.contains(&format!("{FN_A} тестова {why}")),
        "{why:?} not shown: {text}"
    );

    // A production register on the demo server.
    let ui =
        gateway_with_dps("[supervisor.dps]\nendpoint = \"https://cabinet.tax.gov.ua:9443\"").await;
    add_register(&ui.main, &ui.secure, FN_B, "prod").await;
    let (cookie, _) = sign_in(&ui.router).await;
    let r = send(&ui.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = seen(&r.body);
    let why = "фіскальна каса, а адреса тестова — служба з такими налаштуваннями не запуститься";
    assert!(
        text.contains(&format!("{FN_B} фіскальна {why}")),
        "{why:?} not shown: {text}"
    );
}

// ───────────────────────────── settings pages ─────────────────────────────

/// An admin page started without settings says so — 503 and the words — for the pages
/// and for a change, which is not made.
#[tokio::test]
async fn without_settings_the_pages_say_settings_are_unavailable() {
    let ui = ui().await;
    let cookie = login(&ui, "2101").await;
    let csrf = send(&ui.router, get("/pin", Some(&cookie))).await.csrf();
    for path in ["/nova-kasa", &format!("/kasa/{FN_A}/nalashtuvannia")] {
        let r = send(&ui.router, get(path, Some(&cookie))).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path}: {}",
            r.body
        );
        assert!(
            seen(&r.body).contains("Налаштування недоступні"),
            "{path}: {}",
            seen(&r.body)
        );
    }
    let r = send(
        &ui.router,
        post(
            &format!("/kasa/{FN_A}/nalashtuvannia/oflain"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("min_offline_codes", "5"),
                ("max_offline_codes", "50"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert!(seen(&r.body).contains("Налаштування недоступні"));
}

#[tokio::test]
async fn the_settings_of_an_unknown_register_are_not_found_in_words() {
    let ui = wui().await;
    let (cookie, _) = sign_in(&ui.router).await;
    let r = send(
        &ui.router,
        get(&format!("/kasa/{UNKNOWN_FN}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    let text = seen(&r.body);
    assert!(
        text.contains("Касу не знайдено")
            && text.contains(&format!("Каси {UNKNOWN_FN} у шлюзі немає.")),
        "{text}"
    );
}

/// A tax group's rates come back in the form as they are — with a decimal comma.
#[tokio::test]
async fn a_tax_groups_rates_are_shown_as_they_are() {
    let ui = wui().await;
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    cfg::add_tax_group(
        &ui.main,
        &ui.secure,
        AddTaxGroupArgs {
            fn_id: FN_A.into(),
            tx_num: 12,
            letter: "Л".into(),
            dtpr: 1.5,
            txpr: 7.25,
            txal: 2,
        },
    )
    .await
    .unwrap();
    let (cookie, _) = sign_in(&ui.router).await;
    let r = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    ok_page(&r);
    for field in [
        "action=\"/kasa/4000000001/nalashtuvannia/podatky/12\"",
        "name=\"txpr\" value=\"7,25\"",
        "name=\"dtpr\" value=\"1,5\"",
    ] {
        assert!(r.body.contains(field), "{field} missing:\n{}", r.body);
    }
}

/// A failed registration of an UPLOADED key removes what the attempt left behind (the key
/// file, and a certificate fetched for it) — but never a certificate that was already in
/// the keys folder before the upload (`cashier.rs`, `cer_before` keeps only a NEW `.cer`).
#[tokio::test]
async fn a_failed_upload_leaves_a_certificate_that_was_already_there() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A, "test").await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    std::fs::create_dir_all(&ui.keys_dir).unwrap();
    let earlier = ui.keys_dir.join("kasyr.cer");
    std::fs::write(&earlier, b"an operator's certificate placed here earlier").unwrap();

    let r = send(
        &ui.router,
        multipart(
            &format!("/kasa/{FN_A}/kasyr"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("name", NAME),
                ("inn", INN),
                ("password", "not-the-password"),
            ],
            Some(("key_file", "kasyr.jks", &cashier_jks(PASSWORD))),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        !ui.keys_dir.join("kasyr.jks").exists(),
        "the uploaded key is removed after the refusal"
    );
    assert_eq!(
        std::fs::read(&earlier).expect("the earlier certificate is still there"),
        b"an operator's certificate placed here earlier"
    );
    assert!(operators(&ui.secure).await.is_empty());
}
