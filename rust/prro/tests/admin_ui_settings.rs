//! Admin page, slice C — "Нова каса", a register's settings and the "Шлюз" page, through
//! the real router: each change has the same effect and the same audit row as the
//! `prro admin` function it calls (bar the actor, "admin_ui"); refusals come back in words
//! and change nothing; a settings command running beside the service blocks a change; every
//! POST needs a session, its CSRF token and our origin; the gateway page shows the config
//! without its secrets.

mod admin_ui_common;
mod admin_ui_write_common;

use admin_ui_common::{get, post, post_with, send, visible_text};
use admin_ui_write_common::*;
use axum::http::StatusCode;
use prro::admin_w4_z0::{self as cfg, AddFnArgs, AddTaxGroupArgs, OfflineSettings};
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config as fn_repo;
use sqlx::SqlitePool;

fn args(fiscal_number: &str, mode: &str) -> AddFnArgs {
    AddFnArgs {
        fiscal_number: fiscal_number.into(),
        tax_number: "12345678".into(),
        fiscal_mode: mode.into(),
        vat_payer_inn: Some("123456789012".into()),
        org_name: Some("ТОВ Ромашка".into()),
        point_name: Some("Кіоск".into()),
        org_address: Some("м. Київ".into()),
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 2,
        max_offline_codes: 40,
    }
}

async fn cli_add_register(ui: &WUi, fiscal_number: &str) {
    let new = args(fiscal_number, "test").into_new_fn_config().unwrap();
    cfg::add_fn(&ui.main, &ui.secure, &new).await.unwrap();
}

fn register_form<'a>(
    csrf: &'a str,
    fiscal_number: &'a str,
    mode: &'a str,
) -> Vec<(&'a str, &'a str)> {
    vec![
        ("csrf", csrf),
        ("fn", fiscal_number),
        ("tax_number", "12345678"),
        ("fiscal_mode", mode),
        ("vat_payer_inn", "123456789012"),
        ("org_name", "ТОВ Ромашка"),
        ("point_name", "Кіоск"),
        ("org_address", "м. Київ"),
        ("offline_enabled", "1"),
        ("min_offline_codes", "2"),
        ("max_offline_codes", "40"),
    ]
}

/// The register as stored, without its number and timestamps.
async fn register_row(main: &SqlitePool, fiscal_number: &str) -> String {
    let r = fn_repo::get(main, fiscal_number)
        .await
        .unwrap()
        .expect("row");
    format!(
        "{}|{:?}|{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{}|{}",
        r.tax_number,
        r.vat_payer_inn,
        r.fiscal_mode,
        r.org_name,
        r.point_name,
        r.org_address,
        r.tsp_enabled,
        r.offline_enabled,
        r.national_check_enabled,
        r.min_offline_codes,
        r.max_offline_codes
    )
}

/// An audit row with the register's number taken out (FN_A and FN_B rows compare equal).
fn neutral(row: &AuditRow, fiscal_number: &str) -> (String, String, String, Option<String>) {
    (
        row.0.clone(),
        row.2.clone(),
        row.3.clone(),
        row.5.as_ref().map(|p| p.replace(fiscal_number, "<FN>")),
    )
}

#[tokio::test]
async fn a_register_is_added_as_add_fn_adds_it_and_shows_in_the_overview() {
    let ui = wui().await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let before = audit_rows(&ui.main).await.len();
    let r = send(
        &ui.router,
        post(
            "/nova-kasa",
            Some(&cookie),
            &register_form(&csrf, FN_A, "test"),
        ),
    )
    .await;
    ok_page(&r);
    let text = visible_text(&r.body);
    assert!(
        text.contains("Касу додано") && text.contains("тестова"),
        "{text}"
    );
    assert!(
        text.contains(&format!("127.0.0.1:{LISTENER_PORT}")),
        "{text}"
    );
    let by_page = audit_after(&ui.main, before).await;

    // The command line's function on another register: the same row, the same audit row.
    let before = audit_rows(&ui.main).await.len();
    cli_add_register(&ui, FN_B).await;
    let by_cli = audit_after(&ui.main, before).await;
    assert_eq!(
        register_row(&ui.main, FN_A).await,
        register_row(&ui.main, FN_B).await
    );
    assert_eq!(by_page.len(), 1);
    assert_eq!(by_page[0].2, "ADMIN_FN_REGISTERED");
    assert_eq!(neutral(&by_page[0], FN_A), neutral(&by_cli[0], FN_B));
    assert_eq!(by_page[0].4.as_deref(), Some("admin_ui"));
    assert_eq!(by_cli[0].4, None);
    // add-fn's defaults are seeded too.
    assert_eq!(
        cfg::list_payment_methods(&ui.secure, FN_A)
            .await
            .unwrap()
            .len(),
        cfg::list_payment_methods(&ui.secure, FN_B)
            .await
            .unwrap()
            .len()
    );

    let overview = visible_text(&send(&ui.router, get("/", Some(&cookie))).await.body);
    assert!(overview.contains(FN_A), "{overview}");
}

#[tokio::test]
async fn a_production_register_is_production_and_a_missing_listener_is_said() {
    let ui = wui().await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = send(
        &ui.router,
        post(
            "/nova-kasa",
            Some(&cookie),
            &register_form(&csrf, FN_B, "prod"),
        ),
    )
    .await;
    ok_page(&r);
    let text = visible_text(&r.body);
    assert!(text.contains("фіскальна"), "{text}");
    let row = fn_repo::get(&ui.main, FN_B).await.unwrap().unwrap();
    assert_eq!(row.fiscal_mode, FiscalMode::Prod);
    // The config names no listener for it: one was made with it, and its address is shown.
    let made = page_listener(&ui.main, FN_B).await.expect("made");
    assert!(text.contains(&format!("http://127.0.0.1:{made}")), "{text}");

    // A register without one (added before the page made listeners): said, with the way out.
    sqlx::query("DELETE FROM register_listeners")
        .execute(&ui.main)
        .await
        .unwrap();
    let r = send(
        &ui.router,
        get(&format!("/kasa/{FN_B}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    let text = visible_text(&r.body);
    assert!(text.contains("немає слухача"), "{text}");
    assert!(r.body.contains("Створити слухача"), "{}", r.body);
}

/// The port of the register's page-made listener as stored.
async fn page_listener(main: &SqlitePool, fiscal_number: &str) -> Option<u16> {
    prro::db::repositories::register_listeners::list_all(main)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.fiscal_number == fiscal_number)
        .map(|r| r.port)
}

/// The settings page's «Слухач»: a listener made with a port of the person's choice, changed,
/// and refused in words — the gateway's own port, another register's, one out of range, and the
/// one of a register the config file serves — with nothing written by a refusal.
#[tokio::test]
async fn the_listener_section_sets_the_port_and_refuses_in_words() {
    let ui = wui().await;
    cli_add_register(&ui, FN_A).await;
    cli_add_register(&ui, FN_B).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let set = |fiscal_number: &'static str, port: String| {
        let (router, cookie, csrf) = (ui.router.clone(), cookie.clone(), csrf.clone());
        async move {
            let form = [("csrf", csrf.as_str()), ("listener_port", port.as_str())];
            let path = format!("/kasa/{fiscal_number}/nalashtuvannia/slukhach");
            send(&router, post(&path, Some(&cookie), &form)).await
        }
    };
    // A port nothing listens on: reserved for this process, never listening.
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.set_reuseaddr(true).unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = reserved.local_addr().unwrap().port();

    let before = audit_rows(&ui.main).await.len();
    let r = set(FN_B, port.to_string()).await;
    ok_page(&r);
    assert!(
        visible_text(&r.body).contains(&format!("http://127.0.0.1:{port}")),
        "{}",
        r.body
    );
    assert_eq!(page_listener(&ui.main, FN_B).await, Some(port));
    let audit = audit_after(&ui.main, before).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].2, cfg::LISTENER_AUDIT_EVENT);
    assert_eq!(audit[0].4.as_deref(), Some("admin_ui"));

    let before = audit_rows(&ui.main).await.len();
    for (fiscal_number, typed, why) in [
        (FN_B, "18090".to_string(), "займає сам шлюз"),
        (FN_B, LISTENER_PORT.to_string(), "уже має слухач каси"),
        (FN_B, "80".to_string(), "від 1024 до 65535"),
        (FN_B, "70000".to_string(), "від 1024 до 65535"),
        (FN_B, "порт".to_string(), "має бути ціле число"),
        (FN_A, port.to_string(), "prro.toml"),
        (FN_A, String::new(), "prro.toml"),
    ] {
        let r = set(fiscal_number, typed.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{fiscal_number} {typed}");
        let text = visible_text(&r.body);
        assert!(text.contains(why), "{fiscal_number} {typed}: {text}");
    }
    assert_eq!(page_listener(&ui.main, FN_B).await, Some(port));
    assert_eq!(page_listener(&ui.main, FN_A).await, None);
    assert!(audit_after(&ui.main, before).await.is_empty());

    // The payment forms 1-4 of a register with a page-made listener are frozen, as those of one
    // the config file serves.
    let r = send(
        &ui.router,
        post(
            &format!("/kasa/{FN_B}/nalashtuvannia/oplaty/2/vydalyty"),
            Some(&cookie),
            &[("csrf", &csrf)],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("закріплені"), "{}", r.body);
}

#[tokio::test]
async fn register_refusals_are_in_words_and_write_nothing() {
    let ui = wui().await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    cli_add_register(&ui, FN_A).await;
    let before = audit_rows(&ui.main).await.len();
    for (fiscal_number, mode, why) in [
        ("12345", "test", "рівно 10 цифр"),
        ("40000000x3", "test", "рівно 10 цифр"),
        ("4000000003", "", "Оберіть режим"),
        ("4000000003", "staging", "Оберіть режим"),
        (FN_A, "test", "уже є в шлюзі"),
    ] {
        let r = send(
            &ui.router,
            post(
                "/nova-kasa",
                Some(&cookie),
                &register_form(&csrf, fiscal_number, mode),
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{fiscal_number} {mode}");
        assert!(
            visible_text(&r.body).contains(why),
            "{fiscal_number} {mode}: {}",
            r.body
        );
    }
    assert!(fn_repo::get(&ui.main, "4000000003")
        .await
        .unwrap()
        .is_none());
    assert!(audit_after(&ui.main, before).await.is_empty());
}

async fn taxes(secure: &SqlitePool, f: &str) -> Vec<(i64, String, u64, u64, i64)> {
    cfg::list_tax_groups(secure, f)
        .await
        .unwrap()
        .into_iter()
        .map(|t| {
            (
                t.tx_num,
                t.letter,
                t.dtpr.to_bits(),
                t.txpr.to_bits(),
                t.txal,
            )
        })
        .collect()
}

async fn pays(secure: &SqlitePool, f: &str) -> Vec<(i64, String, bool)> {
    cfg::list_payment_methods(secure, f)
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.pay_index, p.name, p.iscash))
        .collect()
}

async fn flags(secure: &SqlitePool, f: &str) -> Vec<(String, String)> {
    cfg::list_flags(secure, f)
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.flag_name, p.flag_value))
        .collect()
}

/// Each settings form against the command line's function: the page changes FN_A, the
/// function FN_B, starting from the same defaults — the settings and the audit rows must
/// come out the same.
#[tokio::test]
async fn every_settings_change_matches_the_command_line() {
    let ui = wui().await;
    cli_add_register(&ui, FN_A).await;
    cli_add_register(&ui, FN_B).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let rs2 = cfg::rs2_fns_of(&ui.cfg);
    let base = format!("/kasa/{FN_A}/nalashtuvannia");

    type Step = (String, Vec<(&'static str, &'static str)>);
    let steps: Vec<Step> = vec![
        (
            format!("{base}/podatky"),
            vec![
                ("tx_num", "12"),
                ("letter", "Л"),
                ("txpr", "20"),
                ("dtpr", "1,5"),
                ("txal", "2"),
            ],
        ),
        (
            format!("{base}/podatky/12"),
            vec![("txpr", "7"), ("dtpr", "1,5"), ("txal", "2")],
        ),
        (format!("{base}/podatky/12/vydalyty"), vec![]),
        (
            format!("{base}/oplaty"),
            vec![("pay_index", "5"), ("name", "Картка Б")],
        ),
        (
            format!("{base}/oplaty/5"),
            vec![("name", "Картка В"), ("cash", "1")],
        ),
        (format!("{base}/oplaty/5/vydalyty"), vec![]),
        (
            format!("{base}/prapory"),
            vec![("name", "useecheckmegovua"), ("value", "1")],
        ),
        (
            format!("{base}/oflain"),
            vec![("min_offline_codes", "3"), ("max_offline_codes", "10")],
        ),
    ];
    for (i, (path, fields)) in steps.iter().enumerate() {
        let before = audit_rows(&ui.main).await.len();
        let mut form = vec![("csrf", csrf.as_str())];
        form.extend(fields.iter().copied());
        let r = send(&ui.router, post(path, Some(&cookie), &form)).await;
        ok_page(&r);
        let by_page = audit_after(&ui.main, before).await;

        let before = audit_rows(&ui.main).await.len();
        let (m, s) = (&ui.main, &ui.secure);
        match i {
            0 => cfg::add_tax_group(
                m,
                s,
                AddTaxGroupArgs {
                    fn_id: FN_B.into(),
                    tx_num: 12,
                    letter: "Л".into(),
                    dtpr: 1.5,
                    txpr: 20.0,
                    txal: 2,
                },
            )
            .await
            .unwrap(),
            1 => cfg::update_tax_rate(m, s, FN_B, 12, Some(1.5), Some(7.0), Some(2))
                .await
                .unwrap(),
            2 => cfg::remove_tax_group(m, s, FN_B, 12).await.unwrap(),
            3 => cfg::add_payment_method(m, s, &rs2, FN_B, 5, "Картка Б", false)
                .await
                .unwrap(),
            4 => cfg::update_payment_method(m, s, &rs2, FN_B, 5, Some("Картка В"), Some(true))
                .await
                .unwrap(),
            5 => cfg::remove_payment_method(m, s, &rs2, FN_B, 5)
                .await
                .unwrap(),
            6 => cfg::set_flag(m, s, FN_B, "useecheckmegovua", "1")
                .await
                .unwrap(),
            7 => cfg::set_offline_settings_by(
                m,
                FN_B,
                OfflineSettings {
                    // The form's box is not ticked: the register may not work offline.
                    offline_enabled: Some(false),
                    min_offline_codes: Some(3),
                    max_offline_codes: Some(10),
                },
                &prro::config::OfflineCfg::default().auto_replenish(),
                None,
            )
            .await
            .unwrap(),
            _ => unreachable!(),
        }
        let by_cli = audit_after(&ui.main, before).await;
        assert_eq!(by_page.len(), 1, "step {i}: {by_page:?}");
        assert_eq!(
            neutral(&by_page[0], FN_A),
            neutral(&by_cli[0], FN_B),
            "step {i}"
        );
        assert_eq!(by_page[0].4.as_deref(), Some("admin_ui"), "step {i}");
        assert_eq!(by_cli[0].4, None, "step {i}");

        // The settings themselves.
        assert_eq!(
            taxes(&ui.secure, FN_A).await,
            taxes(&ui.secure, FN_B).await,
            "step {i}"
        );
        assert_eq!(
            pays(&ui.secure, FN_A).await,
            pays(&ui.secure, FN_B).await,
            "step {i}"
        );
        assert_eq!(
            flags(&ui.secure, FN_A).await,
            flags(&ui.secure, FN_B).await,
            "step {i}"
        );
        assert_eq!(
            register_row(&ui.main, FN_A).await,
            register_row(&ui.main, FN_B).await,
            "step {i}"
        );
    }
    let a = fn_repo::get(&ui.main, FN_A).await.unwrap().unwrap();
    assert_eq!(
        (a.offline_enabled, a.min_offline_codes, a.max_offline_codes),
        (false, 3, 10)
    );
}

/// The two offline-code numbers in the fields of a page's form.
fn code_fields(body: &str) -> (&str, &str) {
    let field = |name: &str| {
        let marker = format!("name=\"{name}\" inputmode=\"numeric\" value=\"");
        let (_, rest) = body.split_once(marker.as_str()).expect("the field");
        rest.split_once('"').expect("its value").0
    };
    (field("min_offline_codes"), field("max_offline_codes"))
}

/// The two numbers as stored: `0` — the register follows the gateway.
async fn stored_codes(ui: &WUi, fiscal_number: &str) -> (i64, i64) {
    let r = fn_repo::get(&ui.main, fiscal_number)
        .await
        .unwrap()
        .expect("row");
    (r.min_offline_codes, r.max_offline_codes)
}

/// «Нова каса» shows the gateway's own numbers, never zeros — the default ones and the ones the
/// config sets — and left as they are the register is stored following the gateway.
#[tokio::test]
async fn a_new_register_shows_the_gateways_code_numbers_and_follows_them() {
    let cases: [(prro::config::OfflineCfg, &'static str, &'static str); 2] = [
        (prro::config::OfflineCfg::default(), "50", "500"),
        (
            prro::config::OfflineCfg {
                auto_replenish_min_free: 120,
                auto_replenish_batch: 900,
                ..Default::default()
            },
            "120",
            "900",
        ),
    ];
    for (offline, min, max) in cases {
        let ui = wui_with(chrono::Utc::now(), |cfg| cfg.offline = offline).await;
        let (cookie, csrf) = sign_in(&ui.router).await;
        let page = send(&ui.router, get("/nova-kasa", Some(&cookie))).await;
        assert_eq!(code_fields(&page.body), (min, max));
        let text = visible_text(&page.body);
        assert!(
            text.contains(&format!(
                "Типово — як у налаштуваннях шлюзу: {min} і {max}."
            )),
            "{text}"
        );
        assert!(!text.contains("0 — як у шлюзі"), "{text}");

        let add = |fiscal_number: &'static str, numbers: (&'static str, &'static str)| {
            let mut form = register_form(&csrf, fiscal_number, "test");
            for (name, value) in form.iter_mut() {
                match *name {
                    "min_offline_codes" => *value = numbers.0,
                    "max_offline_codes" => *value = numbers.1,
                    _ => {}
                }
            }
            send(&ui.router, post("/nova-kasa", Some(&cookie), &form))
        };
        ok_page(&add(FN_A, (min, max)).await);
        assert_eq!(stored_codes(&ui, FN_A).await, (0, 0), "left untouched");
        // Another number is the register's own.
        ok_page(&add(FN_B, ("7", "30")).await);
        assert_eq!(stored_codes(&ui, FN_B).await, (7, 30));
    }
}

/// The settings page of a register: the numbers in force, its own or the gateway's; what equals
/// the gateway's is stored as "follow the gateway", and `0` typed still means that.
#[tokio::test]
async fn a_registers_settings_show_the_code_numbers_in_force() {
    let ui = wui_with(chrono::Utc::now(), |cfg| cfg.offline = Default::default()).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    cli_add_register(&ui, FN_A).await;
    let path = format!("/kasa/{FN_A}/nalashtuvannia");
    let page = send(&ui.router, get(&path, Some(&cookie))).await;
    assert_eq!(code_fields(&page.body), ("2", "40"), "its own");
    assert!(
        visible_text(&page.body).contains("Типово — як у налаштуваннях шлюзу: 50 і 500."),
        "{}",
        page.body
    );

    let offline = format!("{path}/oflain");
    for (typed, stored, shown) in [
        // The gateway's numbers, and zeros: the register follows the gateway.
        (("50", "500"), (0, 0), ("50", "500")),
        (("0", "0"), (0, 0), ("50", "500")),
        (("60", "700"), (60, 700), ("60", "700")),
        // Only the second is its own.
        (("50", "700"), (0, 700), ("50", "700")),
        // Only the first is: the table takes no `0` beside it, so the second is kept as itself.
        (("60", "500"), (60, 500), ("60", "500")),
        (("70", "0"), (70, 500), ("70", "500")),
        // An empty field keeps the register's number.
        (("", ""), (70, 500), ("70", "500")),
        (("50", ""), (0, 0), ("50", "500")),
    ] {
        let form = [
            ("csrf", csrf.as_str()),
            ("offline_enabled", "1"),
            ("min_offline_codes", typed.0),
            ("max_offline_codes", typed.1),
        ];
        let r = send(&ui.router, post(&offline, Some(&cookie), &form)).await;
        ok_page(&r);
        assert_eq!(stored_codes(&ui, FN_A).await, stored, "typed {typed:?}");
        assert_eq!(code_fields(&r.body), shown, "typed {typed:?}");
    }

    // More free codes wanted than a request brings: refused as before, nothing changed.
    let form = [
        ("csrf", csrf.as_str()),
        ("min_offline_codes", "501"),
        ("max_offline_codes", "500"),
    ];
    let r = send(&ui.router, post(&offline, Some(&cookie), &form)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(stored_codes(&ui, FN_A).await, (0, 0));
}

/// A batch not above the minimum — the numbers judged as they are in force — is refused where it is
/// saved, at each entrance: with it the gateway would never ask for codes by itself. The numbers
/// that pass are the ones the automatic request and a request without a size ask by.
#[tokio::test]
async fn a_batch_not_above_the_minimum_is_refused_at_every_entrance() {
    const WHY: &str = "має бути більшою за мінімум вільних";
    let ui = wui_with(chrono::Utc::now(), |cfg| cfg.offline = Default::default()).await;
    let (cookie, csrf) = sign_in(&ui.router).await;

    // «Нова каса», the flat form: nothing is added.
    let mut form = register_form(&csrf, FN_A, "test");
    for (name, value) in form.iter_mut() {
        match *name {
            "min_offline_codes" => *value = "50",
            "max_offline_codes" => *value = "30",
            _ => {}
        }
    }
    let r = send(&ui.router, post("/nova-kasa", Some(&cookie), &form)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(visible_text(&r.body).contains(WHY), "{}", r.body);
    assert!(fn_repo::get(&ui.main, FN_A).await.unwrap().is_none());

    // The register's settings page: its numbers stay.
    cli_add_register(&ui, FN_A).await;
    let offline = format!("/kasa/{FN_A}/nalashtuvannia/oflain");
    for (min, max) in [("50", "30"), ("50", "50"), ("60", "60"), ("2000", "9000")] {
        let form = [
            ("csrf", csrf.as_str()),
            ("offline_enabled", "1"),
            ("min_offline_codes", min),
            ("max_offline_codes", max),
        ];
        let r = send(&ui.router, post(&offline, Some(&cookie), &form)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{min}/{max}: {}", r.body);
        assert!(visible_text(&r.body).contains(WHY), "{min}/{max}");
        assert_eq!(stored_codes(&ui, FN_A).await, (2, 40), "{min}/{max}");
    }

    // The command line, on the gateway's numbers of its config file.
    let cfg_path = ui.dir.path().join("prro.toml");
    let cfg_text = config_toml(ui.dir.path());
    std::fs::write(&cfg_path, &cfg_text).unwrap();
    let general = prro::config::AppConfig::from_toml(&cfg_text)
        .unwrap()
        .offline
        .auto_replenish();
    let change = |min, max| OfflineSettings {
        min_offline_codes: Some(min),
        max_offline_codes: Some(max),
        ..OfflineSettings::default()
    };
    for (min, max, in_force) in [
        (0, general.min_free, (general.min_free, general.min_free)),
        (40, 40, (40, 40)),
    ] {
        let err = cfg::run_set_offline_settings(&cfg_path, FN_A.into(), change(min, max))
            .await
            .expect_err("never above the minimum");
        assert!(
            matches!(
                err,
                cfg::CfgAdminError::OfflineBatchNotAboveMinimum { min, batch }
                    if (min, batch) == in_force
            ),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), 64);
        assert!(err
            .to_string()
            .contains("OFFLINE_CODES_BATCH_NOT_ABOVE_MINIMUM"));
        assert_eq!(stored_codes(&ui, FN_A).await, (2, 40));
    }
    let one_more = general.min_free + 1;
    cfg::run_set_offline_settings(&cfg_path, FN_A.into(), change(0, one_more))
        .await
        .expect("one above the gateway's minimum");
    assert_eq!(stored_codes(&ui, FN_A).await, (0, one_more));

    // Numbers stored before this check existed do not stand in the way of the permission alone.
    sqlx::query("UPDATE fiscal_number_config SET min_offline_codes = 7, max_offline_codes = 7")
        .execute(&ui.main)
        .await
        .unwrap();
    let only_the_permission = OfflineSettings {
        offline_enabled: Some(false),
        ..OfflineSettings::default()
    };
    cfg::run_set_offline_settings(&cfg_path, FN_A.into(), only_the_permission)
        .await
        .expect("no number is changed");
    let a = fn_repo::get(&ui.main, FN_A).await.unwrap().unwrap();
    assert_eq!(
        (a.offline_enabled, a.min_offline_codes, a.max_offline_codes),
        (false, 7, 7)
    );
    // The page's form carries all three: with the pair corrected they are saved in one submit.
    let form = [
        ("csrf", csrf.as_str()),
        ("offline_enabled", "1"),
        ("min_offline_codes", "7"),
        ("max_offline_codes", "90"),
    ];
    ok_page(&send(&ui.router, post(&offline, Some(&cookie), &form)).await);
    let a = fn_repo::get(&ui.main, FN_A).await.unwrap().unwrap();
    assert_eq!(
        (a.offline_enabled, a.min_offline_codes, a.max_offline_codes),
        (true, 7, 90)
    );
}

/// The command line's own entry for the offline settings (the config file, the settings
/// lock): only the values given change.
#[tokio::test]
async fn set_offline_from_the_command_line_changes_only_what_is_given() {
    let ui = wui().await;
    cli_add_register(&ui, FN_A).await;
    let cfg_path = ui.dir.path().join("prro.toml");
    std::fs::write(&cfg_path, config_toml(ui.dir.path())).unwrap();
    cfg::run_set_offline_settings(
        &cfg_path,
        FN_A.into(),
        OfflineSettings {
            max_offline_codes: Some(90),
            ..OfflineSettings::default()
        },
    )
    .await
    .unwrap();
    let a = fn_repo::get(&ui.main, FN_A).await.unwrap().unwrap();
    assert_eq!(
        (a.offline_enabled, a.min_offline_codes, a.max_offline_codes),
        (true, 2, 90)
    );
    let err = cfg::run_set_offline_settings(
        &cfg_path,
        FN_A.into(),
        OfflineSettings {
            min_offline_codes: Some(91),
            ..OfflineSettings::default()
        },
    )
    .await
    .expect_err("min above max");
    assert!(matches!(
        err,
        cfg::CfgAdminError::InvalidOfflineCodeRange(91, 90)
    ));
    assert!(
        cfg::run_set_offline_settings(&cfg_path, FN_A.into(), OfflineSettings::default())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn library_refusals_come_back_in_words_and_change_nothing() {
    let ui = wui().await;
    cli_add_register(&ui, FN_A).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let base = format!("/kasa/{FN_A}/nalashtuvannia");
    let before = audit_rows(&ui.main).await.len();
    let pays_before = cfg::list_payment_methods(&ui.secure, FN_A).await.unwrap();
    for (path, fields, why) in [
        // FN_A has a REST listener: its slots 1..=4 are frozen.
        (format!("{base}/oplaty/1/vydalyty"), vec![], "закріплені"),
        (
            format!("{base}/oplaty/2"),
            vec![("name", "Картка"), ("cash", "1")],
            "безготівковою",
        ),
        (
            format!("{base}/podatky"),
            vec![("tx_num", "1"), ("letter", "Щ")],
            "уже є",
        ),
        (
            format!("{base}/podatky"),
            vec![("tx_num", "x")],
            "ціле число",
        ),
        (
            format!("{base}/oflain"),
            vec![
                ("offline_enabled", "1"),
                ("min_offline_codes", "5"),
                ("max_offline_codes", "2"),
            ],
            "0 ≤ мінімум ≤ максимум",
        ),
    ] {
        let mut form = vec![("csrf", csrf.as_str())];
        form.extend(fields);
        let r = send(&ui.router, post(&path, Some(&cookie), &form)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(visible_text(&r.body).contains(why), "{path}: {}", r.body);
    }
    assert!(audit_after(&ui.main, before).await.is_empty());
    assert_eq!(
        cfg::list_payment_methods(&ui.secure, FN_A).await.unwrap(),
        pays_before
    );
}

#[tokio::test]
async fn a_settings_command_running_beside_the_service_blocks_a_change() {
    let ui = wui().await;
    cli_add_register(&ui, FN_A).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let path = format!("/kasa/{FN_A}/nalashtuvannia/prapory");
    let form = [("csrf", csrf.as_str()), ("name", "x"), ("value", "1")];

    // What `prro admin add-operator` holds while it runs beside the service.
    let held = prro::runtime::singleton::acquire_settings_in_service(&ui.cfg.database.db_path)
        .expect("the settings lock");
    let r = send(&ui.router, post(&path, Some(&cookie), &form)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("інша команда"), "{}", r.body);
    assert!(cfg::list_flags(&ui.secure, FN_A)
        .await
        .unwrap()
        .iter()
        .all(|f| f.flag_name != "x"));
    drop(held);

    let r = send(&ui.router, post(&path, Some(&cookie), &form)).await;
    ok_page(&r);
    assert!(cfg::list_flags(&ui.secure, FN_A)
        .await
        .unwrap()
        .iter()
        .any(|f| f.flag_name == "x"));
    // And the page gave the lock back.
    drop(
        prro::runtime::singleton::acquire_settings_in_service(&ui.cfg.database.db_path)
            .expect("free again"),
    );
}

#[tokio::test]
async fn every_settings_post_needs_a_session_its_token_and_our_origin() {
    let ui = wui().await;
    cli_add_register(&ui, FN_A).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let base = format!("/kasa/{FN_A}/nalashtuvannia");
    let paths = [
        "/nova-kasa".to_string(),
        format!("{base}/oflain"),
        format!("{base}/podatky"),
        format!("{base}/podatky/1"),
        format!("{base}/podatky/1/vydalyty"),
        format!("{base}/oplaty"),
        format!("{base}/oplaty/5"),
        format!("{base}/oplaty/5/vydalyty"),
        format!("{base}/prapory"),
    ];
    let before = audit_rows(&ui.main).await.len();
    let taxes_before = cfg::list_tax_groups(&ui.secure, FN_A).await.unwrap().len();
    for path in &paths {
        let fields = |token: &'static str| {
            vec![
                ("csrf", token),
                ("fn", "4000000009"),
                ("tax_number", "12345678"),
                ("fiscal_mode", "test"),
                ("tx_num", "13"),
                ("letter", "Ю"),
                ("pay_index", "9"),
                ("name", "n"),
                ("value", "v"),
            ]
        };
        let r = send(&ui.router, post(path, None, &fields(""))).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}: no session");
        assert_eq!(r.location(), Some("/login"), "{path}");
        let mut form = fields("");
        form[0].1 = &"f".repeat(64).leak()[..];
        let r = send(&ui.router, post(path, Some(&cookie), &form)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: wrong token");
        let mut form = fields("");
        form[0].1 = Box::leak(csrf.clone().into_boxed_str());
        let r = send(
            &ui.router,
            post_with(path, Some(&cookie), &form, Some("http://evil.example")),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: foreign origin");
        let r = send(&ui.router, post_with(path, Some(&cookie), &form, None)).await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "{path}: no origin, no referer"
        );
    }
    assert!(audit_after(&ui.main, before).await.is_empty());
    assert!(fn_repo::get(&ui.main, "4000000009")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        cfg::list_tax_groups(&ui.secure, FN_A).await.unwrap().len(),
        taxes_before
    );
}

#[tokio::test]
async fn the_gateway_page_shows_the_config_and_no_secret() {
    let ui = wui().await;
    cli_add_register(&ui, FN_A).await;
    // A key file in the keys folder: the page names the folder, never what is in it.
    std::fs::create_dir_all(&ui.keys_dir).unwrap();
    std::fs::write(ui.keys_dir.join("SECRET-KEY-NAME-4417.jks"), b"key").unwrap();
    let (cookie, _) = sign_in(&ui.router).await;
    assert_eq!(
        send(&ui.router, get("/shliuz", None)).await.status,
        StatusCode::SEE_OTHER
    );
    let r = send(&ui.router, get("/shliuz", Some(&cookie))).await;
    ok_page(&r);
    let text = visible_text(&r.body);
    for shown in [
        &format!("127.0.0.1:{LISTENER_PORT}"),
        "pos-1",
        FN_A,
        "https://dps.example.invalid:9443",
        // A test register goes to the address for test registers.
        "https://cabinet.tax.gov.ua:9443",
        "127.0.0.1:18090",
        "77",
        &ui.keys_dir.display().to_string(),
    ] {
        assert!(text.contains(shown), "{shown}: {text}");
    }
    assert!(
        !r.body.contains(ADDRESS_SECRET),
        "a credential in an address"
    );
    assert!(!r.body.contains("operator:"), "the user part of an address");
    assert!(
        !r.body.contains("SECRET-KEY-NAME-4417"),
        "the keys folder listed"
    );
    assert!(text.contains("після перезапуску"), "{text}");
}

/// "Нова каса" — its form and the page after a register is added — and "Шлюз" with the
/// settings at hand mark their own sidebar entry, that one only.
#[tokio::test]
async fn the_new_register_and_gateway_pages_mark_their_section() {
    let ui = wui().await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let added = send(
        &ui.router,
        post(
            "/nova-kasa",
            Some(&cookie),
            &register_form(&csrf, FN_A, "test"),
        ),
    )
    .await;
    let form = send(&ui.router, get("/nova-kasa", Some(&cookie))).await;
    let gateway = send(&ui.router, get("/shliuz", Some(&cookie))).await;
    for (what, page, marked) in [
        ("form", &form, "/nova-kasa"),
        ("added", &added, "/nova-kasa"),
        ("gateway", &gateway, "/shliuz"),
    ] {
        assert_eq!(page.status, StatusCode::OK, "{what}: {}", page.body);
        let b = &page.body;
        let side = &b[b.find("<aside").expect(what)..b.find("</aside>").expect(what)];
        assert_eq!(side.matches("aria-current").count(), 1, "{what}: {side}");
        assert!(
            side.contains(&format!(
                "<a href=\"{marked}\" class=\"on\" aria-current=\"page\">"
            )),
            "{what}: {side}"
        );
    }
}

/// A register's settings: a list of the groups at the top, each a link to its own card, and
/// every group of the page is in the list — in the page's order.
#[tokio::test]
async fn the_settings_page_lists_its_groups_and_each_link_finds_its_card() {
    let ui = wui().await;
    cli_add_register(&ui, FN_A).await;
    let (cookie, _) = sign_in(&ui.router).await;
    let r = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let b = &r.body;
    let toc = &b[b.find("<nav class=\"toc\"").expect("the list")..];
    let toc = &toc[..toc.find("</nav>").unwrap()];
    let listed: Vec<&str> = toc
        .split("href=\"#")
        .skip(1)
        .map(|s| &s[..s.find('"').unwrap()])
        .collect();
    let cards: Vec<&str> = b
        .split("<section class=\"card\" id=\"")
        .skip(1)
        .map(|s| &s[..s.find('"').unwrap()])
        .collect();
    assert_eq!(listed, cards, "{toc}");
    assert_eq!(cards.len(), 11, "{cards:?}");
}
